"""Write tests/fixtures/window_limiter.json for request-security-rs: app/client_api.py's
WindowLimiter (routes plan slice F4) driven through scripted checks with a fake monotonic
clock. Each step sets the clock, checks one key and records what the original did: allowed, or
the HTTPException's status, detail and headers, and then every key in the limiter's order with
the number of times it holds.

The environment is rust/harness/hermetic.py's (a temporary data folder as the working
directory, no network) before anything of app/ is imported. Synthetic values only.
Run from anywhere: python make_window_fixtures.py
"""
from __future__ import annotations

import atexit
import json
import os
import shutil
import sys
import tempfile
from pathlib import Path

CRATE = Path(__file__).resolve().parent
REPO = CRATE.parent.parent
OUT = CRATE / "tests" / "fixtures" / "window_limiter.json"
sys.path.insert(0, str(REPO))
sys.path.insert(0, str(REPO / "rust" / "harness"))
sys.dont_write_bytecode = True

import hermetic  # noqa: E402


def hermetic_folder() -> Path:
    if any(name == "app" or name.startswith("app.") for name in sys.modules):
        raise SystemExit("app/ was imported before the hermetic environment was applied")
    folder = Path(tempfile.mkdtemp(prefix="window-limiter-fixtures-")).resolve()
    hermetic.apply(hermetic.environment(folder))
    os.chdir(folder)
    hermetic.install_network_guard()

    def cleanup() -> None:
        os.chdir(tempfile.gettempdir())
        shutil.rmtree(folder, ignore_errors=True)

    atexit.register(cleanup)
    from app.config import settings
    for path in (settings.db_path, settings.kd_db_path, settings.yasno_db_path):
        if not Path(path).resolve().is_relative_to(folder):
            raise SystemExit(f"a database path outside the temporary folder: {path}")
    return folder


# Scenarios: (name, maximum_keys, steps); a step is (time, key, maximum, window) or
# (time, key, maximum) for the default window. Keys are tuples as the callers build them, or a
# bare int (mqtt_api's user id); the fixture names them by repr().
SCENARIOS = [
    ("two_a_minute", 4096, [
        (100.0, ("ip", "a"), 2), (100.0, ("ip", "a"), 2), (100.0, ("ip", "a"), 2),
        (159.999, ("ip", "a"), 2), (160.0, ("ip", "a"), 2), (160.0, ("ip", "a"), 2),
        (219.5, ("ip", "a"), 2), (220.0, ("ip", "a"), 2), (500.0, ("ip", "a"), 2),
    ]),
    ("refused_requests_are_not_counted", 4096, [
        (0.0, ("user", 1), 1), (1.0, ("user", 1), 1), (2.0, ("user", 1), 1),
        (59.0, ("user", 1), 1), (60.0, ("user", 1), 1), (61.0, ("user", 1), 1),
    ]),
    ("eviction_order", 3, [
        (1.0, ("ip", "a"), 5), (2.0, ("ip", "b"), 5), (3.0, ("ip", "c"), 5),
        (4.0, ("ip", "a"), 5), (5.0, ("ip", "d"), 5), (6.0, ("ip", "b"), 5),
        (7.0, ("ip", "c"), 0), (8.0, ("ip", "e"), 5), (9.0, ("ip", "a"), 5),
    ]),
    ("refused_key_moves_to_the_end", 2, [
        (1.0, ("login", "x"), 1), (2.0, ("login", "y"), 1), (3.0, ("login", "x"), 1),
        (4.0, ("login", "z"), 1), (5.0, ("login", "y"), 1),
    ]),
    ("no_keys_kept", 0, [
        (1.0, ("ip", "a"), 1), (2.0, ("ip", "a"), 1), (3.0, ("ip", "b"), 0),
    ]),
    ("one_key_kept", 1, [
        (1.0, ("ip", "a"), 1), (2.0, ("ip", "a"), 1), (3.0, ("ip", "b"), 1), (4.0, ("ip", "a"), 1),
    ]),
    ("windows", 4096, [
        (10.0, ("account", 7), 2, 0), (10.0, ("account", 7), 2, 0), (10.0, ("account", 7), 2, 0),
        (10.0, ("account", 7), 2, 5), (14.0, ("account", 7), 2, 5), (15.0, ("account", 7), 2, 5),
        (15.0, ("account", 7), 2, -3), (16.0, ("account", 7), 1, 1000000),
        (17.0, ("account", 7), 1, 1000000), (18.0, ("account", 7), 3, 2),
    ]),
    ("clock_going_back_and_fractions", 4096, [
        (1000.25, ("subject", 3, 42), 2), (999.75, ("subject", 3, 42), 2),
        (1000.0, ("subject", 3, 42), 2), (1059.75, ("subject", 3, 42), 2),
        (1060.25, ("subject", 3, 42), 2), (1060.2500001, ("subject", 3, 42), 2),
        (0.1 + 0.2, ("subject", 3, 42), 5), (60.3, ("subject", 3, 42), 5),
    ]),
    ("bare_int_keys", 4096, [
        (5.0, 12, 5), (5.0, 12, 5), (5.0, 13, 5), (5.0, 12, 5), (5.0, 12, 5), (5.0, 12, 5),
        (5.0, 12, 5), (64.0, 12, 5), (65.0, 12, 5),
    ]),
    ("many_keys", 4, [
        (float(t), ("upstream-ip", f"10.0.0.{t % 7}"), 2) for t in range(30)
    ]),
]


def run(client_api) -> list[dict]:
    from fastapi import HTTPException

    out = []
    for name, maximum_keys, steps in SCENARIOS:
        now = [0.0]
        limiter = client_api.WindowLimiter(clock=lambda: now[0], maximum_keys=maximum_keys)
        observed = []
        for step in steps:
            now[0] = step[0]
            key, maximum = step[1], step[2]
            args = (key, maximum) if len(step) == 3 else (key, maximum, step[3])
            try:
                limiter.check(*args)
                result = None
            except HTTPException as exc:
                result = {"status": exc.status_code, "detail": exc.detail,
                          "headers": [[k, v] for k, v in (exc.headers or {}).items()]}
            observed.append({
                "time": step[0], "key": repr(key), "maximum": maximum,
                "window": step[3] if len(step) == 4 else None, "refused": result,
                "keys": [[repr(k), len(v)] for k, v in limiter.entries.items()],
            })
        out.append({"name": name, "maximum_keys": maximum_keys, "steps": observed})
    return out


def main() -> None:
    hermetic_folder()
    from app import client_api

    fixture = {
        "default_maximum_keys": client_api.WindowLimiter().maximum_keys,
        "default_window": client_api.WindowLimiter.check.__defaults__[0],
        "scenarios": run(client_api),
    }
    # One step a line, so a regenerated fixture diffs by step.
    def dumps(value) -> str:
        return json.dumps(value, ensure_ascii=False)

    scenarios = ",\n".join(
        '{"name": %s, "maximum_keys": %d, "steps": [\n%s]}'
        % (dumps(s["name"]), s["maximum_keys"], ",\n".join(dumps(step) for step in s["steps"]))
        for s in fixture["scenarios"])
    text = ('{"default_maximum_keys": %d, "default_window": %d, "scenarios": [\n%s]}\n'
            % (fixture["default_maximum_keys"], fixture["default_window"], scenarios))
    if json.loads(text) != fixture:
        raise SystemExit("the fixture text does not read back as the fixture")
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(text, encoding="utf-8", newline="\n")
    print(f"wrote {OUT.relative_to(REPO)}: {sum(len(s['steps']) for s in fixture['scenarios'])} steps")


if __name__ == "__main__":
    main()
