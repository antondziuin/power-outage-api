"""Bridge seam for app/config.py; not part of the original and never imported by app/.

app/config.py exports only the `Settings` dataclass, built from the process environment at
construction, which the bridge cannot carry (a class whose fields read `os.environ`).
`settings_from_env` is the data-only form rust/config-rs ports: it builds `Settings()` from an
explicit map of variables instead of the process environment and returns its fields as a dict,
or raises what `Settings()` raises. Nothing in it changes the original's behavior:

* `os.environ` is swapped for a plain dict copy of `env` while `Settings()` runs, so every
  `os.getenv` of app/config.py reads the map (case-sensitive, as a map is).
* `PROJECT_ROOT` is set to a fixed `CASE_PROJECT_ROOT` for the call, so the defaults built on
  it (`kd_db_path`, `yasno_db_path`, `admin_password_file`) do not record this machine's path.
* `integration_grouped_journal_sources` (a tuple) is returned as a list.

The env map holds what `os.environ` can hold: str keys and values (TypeError otherwise).
"""
from __future__ import annotations

import dataclasses
import os
import sys
from pathlib import Path


def _repo_root() -> Path:
    for base in (Path(__file__).resolve(), Path.cwd().resolve()):
        for folder in (base, *base.parents):
            if (folder / "app" / "config.py").is_file():
                return folder
    raise RuntimeError("app/config.py not found above " + __file__)


_ROOT = _repo_root()
if str(_ROOT) not in sys.path:
    sys.path.insert(0, str(_ROOT))

from app import config as _config  # noqa: E402

CASE_PROJECT_ROOT = r"C:\project" if os.name == "nt" else "/project"
_inside = []


def settings_from_env(env: dict[str, str]) -> dict:
    if not isinstance(env, dict):
        raise TypeError("env must be a dict of str to str")
    for key, value in env.items():
        if not isinstance(key, str) or not isinstance(value, str):
            raise TypeError("env must be a dict of str to str")
        key.encode("utf-8")
        value.encode("utf-8")
    saved_environ, saved_root = os.environ, _config.PROJECT_ROOT
    os.environ = dict(env)
    _config.PROJECT_ROOT = Path(CASE_PROJECT_ROOT)
    _inside.append(True)
    try:
        settings = _config.Settings()
    finally:
        _inside.pop()
        os.environ = saved_environ
        _config.PROJECT_ROOT = saved_root
    fields = {field.name: getattr(settings, field.name) for field in dataclasses.fields(settings)}
    fields["integration_grouped_journal_sources"] = list(fields["integration_grouped_journal_sources"])
    return fields
