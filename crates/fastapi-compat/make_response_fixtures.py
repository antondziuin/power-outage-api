"""Write the response-side fixtures of fastapi-compat (routes plan section 4 item 5, slice F3)
from the original's own stack.

    python rust/fastapi-compat/make_response_fixtures.py

Everything runs on the installed FastAPI 0.135.2, Starlette 1.0.0, pydantic 2.12.5
(pydantic-core 2.41.5) and uvicorn 0.42.0 (CPython 3.13), under rust/harness/hermetic.py's
environment in a temporary working folder (no network; app.config's paths checked to be inside
that folder before app.main is imported). Requests are raw ASGI calls, except
response_depth.json, which asks app.main under uvicorn on 127.0.0.1 (in a launcher child process
and in a worker thread).

* tests/fixtures/json.json: values decoded by json.loads, written by Starlette's
  `JSONResponse.render`, by app/fast_json.py's `json_response`, by `json.dumps(ensure_ascii=True)`
  (the body of main.py's invalid_request), and by FastAPI as a route's result: without a return
  annotation (`jsonable_encoder`, then `JSONResponse`) and with `-> dict[str, Any]`
  (`serialize_response(dump_json=True)`, pydantic's `dump_json`). A write that raises records the
  exception class.
* tests/fixtures/models.json: FastAPI's response_model serializer (validation in Python lax
  mode, then `dump_json`): one-field models of every field type the app's response models use,
  asked with values of every JSON kind; defaults and extra keys; the app's own SweepOverview,
  SweepSource, AddressDataSummary and StoredSourceStreets with crafted dicts and their field
  lists; the status codes without a body and the headers of an injected `Response`.
* tests/fixtures/cookies.json: `Response.set_cookie` / `delete_cookie` (http.cookies.SimpleCookie)
  with the wall clock fixed: the `set-cookie` value or the exception class.
* tests/fixtures/handlers.json: main.py's `invalid_request` (crafted and real validation errors,
  several paths), client_api.py's PrivateRoute (its 422 and merged HTTPException headers),
  proxy.py's _ProxyAdminRoute 422, FastAPI's `http_exception_handler` with str, dict, list and
  default details and headers, main.py's `unhandled` 500 with its `dtek.api` log record, and the
  same answers through app.main's whole middleware stack.
* tests/fixtures/response_depth.json: the deepest list nesting each response path writes before
  the original's 500 (jsonable_encoder, JSONResponse in an async and in a sync endpoint,
  dump_json) in app.main as production starts it (deploy/iis_launcher.py's main() in a hermetic
  child process, launcher_depth.py --response-routes: uvicorn 0.42 with httptools, Server.run in
  the main thread), the same under Server.run in a worker thread of this process (how it was
  first measured), and the `uvicorn.error` record of an unhandled exception.

Synthetic values only; no path of this machine is written.
"""
import asyncio
import atexit
import gc
import json
import logging
import os
import shutil
import sqlite3
import sys
import tempfile
import time
from pathlib import Path
from typing import Annotated, Any, Literal

CRATE = Path(__file__).resolve().parent
REPO = CRATE.parent.parent
OUT = CRATE / "tests" / "fixtures"
sys.path.insert(0, str(REPO))
sys.path.insert(0, str(REPO / "rust" / "harness"))
sys.dont_write_bytecode = True

import hermetic  # noqa: E402

VERSIONS = {"fastapi": "0.135.2", "starlette": "1.0.0", "pydantic": "2.12.5",
            "pydantic_core": "2.41.5", "uvicorn": "0.42.0"}
# 2026-11-20T08:00:00Z, the harness clock (POWER_TEST_NOW).
NOW = 1795161600.0


# ---------- the hermetic folder ----------

def cleanup(folder: Path) -> None:
    """Close every SQLite connection still alive and leave the folder before removing it."""
    for thing in gc.get_objects():
        if isinstance(thing, sqlite3.Connection):
            try:
                thing.close()
            except sqlite3.Error:
                pass
    os.chdir(folder.parent)
    shutil.rmtree(folder, ignore_errors=True)


def hermetic_folder() -> Path:
    """A temporary data folder as the working directory, with the harness environment applied
    BEFORE anything of app/ is imported."""
    if any(name == "app" or name.startswith("app.") for name in sys.modules):
        raise SystemExit("app/ was imported before the hermetic environment was applied")
    folder = Path(tempfile.mkdtemp(prefix="fastapi-compat-response-")).resolve()
    atexit.register(cleanup, folder)
    sources = [{"id": "dtek-kyiv", "name": "Київ", "provider": "ДТЕК", "region": "kyiv",
                "url": "https://example.invalid/", "adapter": "dtek", "enabled": False}]
    (folder / "sources.json").write_text(json.dumps(sources, ensure_ascii=False), encoding="utf-8")
    hermetic.apply(hermetic.environment(folder))
    os.chdir(folder)
    hermetic.install_network_guard()
    from app.config import settings
    for path in (settings.db_path, settings.kd_db_path, settings.yasno_db_path):
        if not Path(path).resolve().is_relative_to(folder):
            raise SystemExit(f"a database path outside the temporary folder: {path}")
    return folder


def check_versions() -> None:
    import fastapi
    import pydantic
    import pydantic_core
    import starlette
    import uvicorn
    found = {"fastapi": fastapi.__version__, "starlette": starlette.__version__,
             "pydantic": pydantic.VERSION, "pydantic_core": pydantic_core.__version__,
             "uvicorn": uvicorn.__version__}
    if found != VERSIONS:
        raise SystemExit(f"refusing other versions than {VERSIONS}: {found}")


# ---------- raw ASGI ----------

def latin1(data: bytes) -> str:
    return data.decode("latin-1")


async def call(app: Any, method: str, path: str, query: str = "", body: bytes = b"",
               headers: list[tuple[str, str]] | None = None) -> dict[str, Any]:
    """One request through `app` with the scope uvicorn would build. An exception the app
    raises after its answer (ServerErrorMiddleware re-raises) is recorded by class."""
    raw_path = path.encode("utf-8")
    scope = {
        "type": "http", "asgi": {"version": "3.0", "spec_version": "2.3"}, "http_version": "1.1",
        "method": method, "scheme": "http", "path": path, "raw_path": raw_path,
        "query_string": query.encode("latin-1"), "root_path": "",
        "headers": [(k.encode("latin-1"), v.encode("latin-1")) for k, v in (headers or [])],
        "server": ("127.0.0.1", 8080), "client": ("127.0.0.1", 50000), "state": {},
    }
    sent = [{"type": "http.request", "body": body, "more_body": False}]
    messages: list[dict[str, Any]] = []

    async def receive() -> dict[str, Any]:
        if sent:
            return sent.pop(0)
        await asyncio.sleep(3600)
        return {"type": "http.disconnect"}

    async def send(message: dict[str, Any]) -> None:
        messages.append(message)

    raised = None
    try:
        await app(scope, receive, send)
    except Exception as exc:  # noqa: BLE001 - recorded
        raised = type(exc).__name__
    out: dict[str, Any] = {"raised": raised}
    start = next((m for m in messages if m["type"] == "http.response.start"), None)
    if start is not None:
        out["status"] = start["status"]
        out["headers"] = [[latin1(k), latin1(v)] for k, v in start["headers"]]
        out["body"] = b"".join(m.get("body", b"") for m in messages
                               if m["type"] == "http.response.body").decode("utf-8")
    return out


def run(app: Any, requests: list[tuple]) -> list[dict[str, Any]]:
    async def all_of() -> list[dict[str, Any]]:
        return [await call(app, *request) for request in requests]
    return asyncio.run(all_of())


def response_parts(response: Any) -> dict[str, Any]:
    return {"status": response.status_code,
            "headers": [[latin1(k), latin1(v)] for k, v in response.raw_headers],
            "body": response.body.decode("utf-8")}


# ---------- json.json ----------

def nest(levels: int, inner: Any = 0) -> Any:
    value = inner
    for _ in range(levels):
        value = [value]
    return value


CONTROLS = "".join(chr(c) for c in range(32)) + "\x7f"
JSON_TEXTS = [
    "null", "true", "false", "0", "-0", "1", "-1", "9007199254740993", "18446744073709551616",
    "-170141183460469231731687303715884105728", "7" * 4300,
    "0.0", "-0.0", "1.5", "0.1", "1e16", "1e-7", "1e15", "123456789012345678.0", "1e300",
    "5e-324", "1.7976931348623157e308", "2.5e-5", "100.0", "1e22", "1e21", "0.30000000000000004",
    "1e-5", "0.0001", "-2.5e-10", "NaN", "Infinity", "-Infinity", "[1, NaN]", '{"a": {"b": -Infinity}}',
    '""', '"plain"', json.dumps(CONTROLS), '"\\u007f\\u0080\\u00ff\\u2028\\u2029\\ufeff"',
    '"Не знайдено"', '"\\ud83d\\ude00 \\u00e9"', '"quote\\" back\\\\ slash / </script>"',
    "[]", "{}", "[1, [2, [3]]]", '{"b": 1, "a": 2}', '{"a": 1, "a": 2, "b": 3}',
    '{"a": {"_sa": 1, "_sab": 2, "x_sa": 3, "_SA": 4, "_s": 5}}', '{"_sa": 1}',
    '[{"_sa_x": null, "y": [{"_sa": 1}]}]', '{"": 0, "Ключ": "значення", "😀": [true, false, null]}',
    '{"k": [1, {"z": [], "y": {}}], "n": null, "f": 1.0, "i": 10}',
    '{"code": "watch_limit_reached", "message": "Перевищено ліміт вулиць інтеграції"}',
]
DUMP_DEPTHS = [1, 2, 98, 99, 100, 101, 102]


def value_of(text: str) -> Any:
    return json.loads(text)


def written(function: Any) -> dict[str, Any]:
    try:
        data = function()
    except Exception as exc:  # noqa: BLE001 - recorded
        return {"error": type(exc).__name__}
    if isinstance(data, bytes):
        data = data.decode("utf-8")
    return {"text": data}


def json_fixture() -> list[dict[str, Any]]:
    from fastapi import FastAPI
    from fastapi.encoders import jsonable_encoder
    from starlette.responses import JSONResponse

    from app.fast_json import json_response

    values = [value_of(text) for text in JSON_TEXTS]
    app = FastAPI()

    @app.get("/plain/{index}")
    async def plain(index: int):  # noqa: ANN202 - no annotation: jsonable_encoder
        return values[index]

    @app.get("/dict/{index}")
    async def dict_any(index: int) -> dict[str, Any]:
        return {"v": values[index]}

    out = []
    plain_answers = run(app, [("GET", f"/plain/{i}") for i in range(len(values))])
    dict_answers = run(app, [("GET", f"/dict/{i}") for i in range(len(values))])
    for text, value, via_plain, via_dict in zip(JSON_TEXTS, values, plain_answers, dict_answers):
        entry = {
            "value": text,
            "render": written(lambda: JSONResponse(value).body),
            "fast": written(lambda: json_response(value).body),
            "jsonable": written(lambda: JSONResponse(jsonable_encoder(value)).body),
            "ascii": written(lambda: json.dumps(value, ensure_ascii=True)),
            "route_plain": via_plain,
            "route_dict": via_dict,
        }
        out.append(entry)
    return out


def dump_depth_fixture() -> list[dict[str, Any]]:
    from fastapi import FastAPI
    app = FastAPI()

    @app.get("/dict/{levels}")
    async def dict_any(levels: int) -> dict[str, Any]:
        return {"v": nest(levels)}

    answers = run(app, [("GET", f"/dict/{n}") for n in DUMP_DEPTHS])
    return [{"levels": n, "status": a.get("status"), "raised": a["raised"]}
            for n, a in zip(DUMP_DEPTHS, answers)]


# ---------- models.json ----------

MODEL_INPUTS = [
    "0", "1", "-1", "2", "1.0", "1.5", "-0.0", "1e300", "NaN", "Infinity", "true", "false", "null",
    '""', '"1"', '" 2 "', '"1.5"', '"1e3"', '"true"', '"yes"', '"off"', '"all"', '"x"', '"inf"',
    '"1_000"', '"0x10"', "[]", '["a"]', '[1, "2"]', "{}", '{"a": 1}', '{"a": "1", "b": null, "c": 3}',
    '{"a": 1.5}', '[{"a": 1}]', '[{"a": true, "b": "x"}, {"a": 2.0}]', "9223372036854775808",
    "-9223372036854775809", "1e19",
]


def model_fixture() -> dict[str, Any]:
    from fastapi import FastAPI, Response
    from pydantic import BaseModel, Field, create_model

    from app.admin_address_api import AddressDataSummary, StoredSourceStreets
    from app.admin_sweep_api import SweepOverview, SweepSource

    class Inner(BaseModel):
        a: int
        b: str | None = None

    types = {
        "int": int, "float": float, "bool": bool, "str": str,
        "literal": Literal["all", "missing"], "optional_int": int | None,
        "optional_float": float | None, "optional_str": str | None, "list_str": list[str],
        "list_int": list[int], "any": Any, "dict_any": dict[str, Any],
        "int_ge0": Annotated[int, Field(ge=0)], "float_ge0": Annotated[float, Field(ge=0)],
        "inner": Inner, "optional_inner": Inner | None, "list_inner": list[Inner],
    }
    models = {name: create_model(f"M_{name}", v=(kind, ...)) for name, kind in types.items()}

    class Defaults(BaseModel):
        z: int = 5
        a: list[str] = Field(default_factory=list)
        m: str | None = None
        f: float = 1
        n: Inner | None = None

    inputs = [value_of(text) for text in MODEL_INPUTS]
    app = FastAPI()

    def add(path: str, model: Any, value_of_index: Any, status: int | None = None) -> None:
        async def endpoint(index: int):  # noqa: ANN202
            return value_of_index(index)
        app.add_api_route(path, endpoint, methods=["GET"], response_model=model,
                          status_code=status)

    for name, model in models.items():
        add(f"/one/{name}/{{index}}", model, lambda i: {"v": inputs[i]})
    requests = [("GET", f"/one/{name}/{i}") for name in models for i in range(len(inputs))]
    answers = run(app, requests)
    scalar = []
    at = 0
    for name in models:
        for text in MODEL_INPUTS:
            answer = answers[at]
            at += 1
            scalar.append({"type": name, "value": text, "status": answer.get("status"),
                           "body": answer.get("body") if answer.get("status") == 200 else None,
                           "raised": answer["raised"]})

    default_inputs = ['{}', '{"z": 1, "extra": 2, "a": ["x"], "f": 2}', '{"m": "x", "z": null}',
                      '{"n": {"a": 1, "q": 2}, "f": true}', '{"n": {"b": "x"}}', '[]']
    default_values = [value_of(t) for t in default_inputs]
    add("/defaults/{index}", Defaults, lambda i: default_values[i])
    defaults = []
    for text, answer in zip(default_inputs, run(app, [("GET", f"/defaults/{i}")
                                                       for i in range(len(default_inputs))])):
        defaults.append({"value": text, "status": answer.get("status"),
                         "body": answer.get("body") if answer.get("status") == 200 else None,
                         "raised": answer["raised"]})

    sweep_job = {
        "mode": "all", "state": "running", "paused_reason": None, "phase": "pacing",
        "settings": {"delay_seconds": 2, "period_seconds": 86400, "use_proxy": 0},
        "effective_delay_seconds": 2.5, "progress": {
            "started_at": "2026-11-20T07:00:00+00:00", "total": 10, "done": 3, "ok": 2, "errors": 1,
            "skipped": 0, "provider_failures": 1, "houses_found": 40, "houses_with_groups": 39,
            "new_houses": 5, "new_streets_with_data": 1, "ignored": "x"},
        "recent_errors": [{"settlement": "Київ", "street": "вул. Тест", "at": "2026-11-20T07:01:00+00:00",
                           "kind": "HTTP_403", "message": "Заборонено"}],
        "totals": {"requests": 4, "ok": 2, "errors": 1, "houses": 40, "new_houses": 5},
        "eta_seconds": 17, "next_request_at": "2026-11-20T08:00:02+00:00",
    }
    group_sweep = {
        "enabled": True, "settings": {"delay_seconds": 5, "enabled": 1},
        "coverage": {"dtek_houses": 1, "yasno_houses": 2, "yasno_only_houses": 1, "shared_houses": 1,
                     "total_houses": 2, "contribution_percent": 50, "counted_at": "2026-11-20T08:00:00+00:00",
                     "dtek_streets": 1, "yasno_streets": 1, "total_streets": 1,
                     "task_contribution_percent": 12.5},
        "modes": ["all"], "state": "disabled", "streets_done": 0, "houses_checked": 0,
        "groups_found": 0, "errors": 0,
    }
    sweep_source = {
        "source_id": "dtek-kyiv", "name": "Київ", "region": "kyiv", "enabled": True,
        "supported": True, "available": False, "unavailable_reason": "Немає довідника",
        "catalog": {"revision": 3, "streets_total": 10, "streets_with_data": 4,
                    "streets_without_data": 6, "never_attempted": 5, "failed_without_data": 1,
                    "covered_streets": 2, "houses_known": 40, "counted_at": "2026-11-20T08:00:00+00:00"},
        "provider_state": {"paused": False, "paused_for_seconds": 0, "slowdown": 1,
                           "consecutive_failures": 0, "using_proxy": False, "resume_at": None},
        "requests_per_hour": 1440, "jobs": {"all": sweep_job, "missing": {**sweep_job, "mode": "missing",
                                                                           "state": "idle", "phase": None}},
        "group_sweep": group_sweep, "unknown": [1, 2],
    }
    overview = {"server_time": "2026-11-20T08:00:00+00:00", "enabled": True,
                "limits": {"min_delay_seconds": 0.5, "max_delay_seconds": 600, "default_delay_seconds": 2,
                           "min_period_seconds": {"all": 3600, "missing": 0}, "max_period_seconds": 2592000,
                           "default_period_seconds": {"all": 86400, "missing": 0}},
                "sources": [sweep_source, {**sweep_source, "source_id": "oe-chernihiv", "catalog": None,
                                           "catalog_collection": {"automatic": False, "interval_seconds": 0,
                                                                  "running": False},
                                           "group_sweep": None}]}
    counts = {"addresses_count": 3, "active_addresses_count": 2, "archived_addresses_count": 1,
              "streets_count": 1, "buildings_count": 7}
    source_info = {"source_id": "dtek-kyiv", "name": "Київ", "provider": "ДТЕК", "region": "kyiv",
                   "enabled": True, "address_collection_supported": True}
    summary = {"sources": [{**source_info, **counts}], "total": 5, "totals": counts}
    streets = {**source_info, "streets_count": 1, "buildings_count": 2, "streets": [
        {"settlement": "Київ", "street": "вул. Тест", "buildings_count": 2, "buildings": [
            {"building": "1", "groups": ["GPV1.1"], "response_id": 7, "last_checked_at": "2026-11-20T07:00:00+00:00"},
            {"building": "2А", "groups": [], "response_id": 8, "last_checked_at": "2026-11-20T07:00:00+00:00"}]}]}
    real = {
        "SweepOverview": (SweepOverview, [overview,
                                          {**overview, "sources": []},
                                          {**overview, "enabled": "maybe"},
                                          {**overview, "limits": {**overview["limits"], "max_period_seconds": 1.5}}]),
        "SweepSource": (SweepSource, [sweep_source,
                                      {**sweep_source, "jobs": {"all": sweep_job}},
                                      {**sweep_source, "requests_per_hour": "12"},
                                      {**sweep_source, "group_sweep": {**group_sweep, "state": "nope"}}]),
        "AddressDataSummary": (AddressDataSummary, [summary,
                                                    {**summary, "total": -1},
                                                    {**summary, "totals": {**counts, "streets_count": True}}]),
        "StoredSourceStreets": (StoredSourceStreets, [streets,
                                                      {**streets, "streets": [{**streets["streets"][0], "buildings_count": -2}]},
                                                      {**streets, "provider": None}]),
    }
    real_out = []
    for name, (model, values) in real.items():
        add(f"/real/{name}/{{index}}", model, lambda i, values=values: values[i])
        answers = run(app, [("GET", f"/real/{name}/{i}") for i in range(len(values))])
        for value, answer in zip(values, answers):
            real_out.append({"model": name, "value": json.dumps(value, ensure_ascii=False),
                             "status": answer.get("status"),
                             "body": answer.get("body") if answer.get("status") == 200 else None,
                             "raised": answer["raised"]})

    def fields_of(model: Any, seen: dict[str, Any]) -> None:
        if model.__name__ in seen:
            return
        rows = []
        seen[model.__name__] = rows
        for field_name, info in model.model_fields.items():
            if info.is_required():
                default = "required"
            elif info.default_factory is not None:
                default = "factory " + json.dumps(info.default_factory())
            else:
                default = "default " + json.dumps(info.default)
            bounds = [repr(m) for m in info.metadata]
            rows.append([field_name, repr(info.annotation).replace("typing.", ""), default, bounds])
            for arg in _models_in(info.annotation):
                fields_of(arg, seen)

    schemas: dict[str, Any] = {}
    for model in (SweepOverview, SweepSource, AddressDataSummary, StoredSourceStreets):
        fields_of(model, schemas)

    # Status codes without a body, and the headers of an injected Response.
    heads = []
    for status in (200, 201, 202, 204, 205, 304):
        async def with_headers(response: Response) -> dict[str, Any]:
            response.headers["Cache-Control"] = "no-store"
            response.headers["Vary"] = "Cookie"
            response.set_cookie("power_admin", "tok.en", max_age=60, httponly=True)
            return {"authenticated": True}

        async def plain_status():  # noqa: ANN202
            return {"a": 1}

        if status < 204:
            # FastAPI refuses a response model with a status that has no body.
            app.add_api_route(f"/head/dict/{status}", with_headers, methods=["GET"], status_code=status)
        app.add_api_route(f"/head/plain/{status}", plain_status, methods=["GET"], status_code=status)
    for status in (200, 201, 202, 204, 205, 304):
        for kind in ("dict", "plain") if status < 204 else ("plain",):
            answer = run(app, [("GET", f"/head/{kind}/{status}")])[0]
            heads.append({"kind": kind, "status": status, "answer": answer})
    # pydantic's depth guard inside a model: an Any field and a dict[str, Any] field.
    depth_levels = [96, 97, 98, 99, 100]
    add("/depth/any/{index}", models["any"], lambda i: {"v": nest(depth_levels[i])})
    add("/depth/dict/{index}", models["dict_any"], lambda i: {"v": {"w": nest(depth_levels[i])}})
    model_depth = []
    for kind in ("any", "dict"):
        answers = run(app, [("GET", f"/depth/{kind}/{i}") for i in range(len(depth_levels))])
        for levels, answer in zip(depth_levels, answers):
            model_depth.append({"field": kind, "levels": levels, "status": answer.get("status"),
                                "raised": answer["raised"]})
    return {"scalar": scalar, "defaults": defaults, "real": real_out, "schemas": schemas,
            "heads": heads, "depth": model_depth}


def _models_in(annotation: Any) -> list[Any]:
    from pydantic import BaseModel
    found = []
    if isinstance(annotation, type) and issubclass(annotation, BaseModel):
        found.append(annotation)
    for arg in getattr(annotation, "__args__", ()) or ():
        found.extend(_models_in(arg))
    return found


# ---------- cookies.json ----------

COOKIE_CASES: list[tuple[str, dict[str, Any]]] = [
    ("set", {"key": "power_admin", "value": "AbC-_9.x.y", "max_age": 2592000, "path": "/",
             "httponly": True, "samesite": "lax", "secure": False}),
    ("set", {"key": "power_admin", "value": "AbC-_9.x.y", "max_age": 2592000, "path": "/",
             "httponly": True, "samesite": "lax", "secure": True}),
    ("delete", {"key": "power_admin", "path": "/", "httponly": True, "samesite": "lax", "secure": False}),
    ("delete", {"key": "power_admin", "path": "/", "httponly": True, "samesite": "lax", "secure": True}),
    ("delete", {"key": "a"}),
    ("set", {"key": "a"}),
    ("set", {"key": "a", "value": ""}),
    ("set", {"key": "a", "value": "a b"}),
    ("set", {"key": "a", "value": 'q"uote'}),
    ("set", {"key": "a", "value": "back\\slash"}),
    ("set", {"key": "a", "value": "semi;colon,comma"}),
    ("set", {"key": "a", "value": "\x00\x1f\x7f\x80\xa0"}),
    ("set", {"key": "a", "value": "é(){}<>=?@[]/"}),
    ("set", {"key": "a", "value": "Ж"}),
    ("set", {"key": "a", "value": "!#$%&'*+-.^_`|~:"}),
    ("set", {"key": "a", "value": "plain", "samesite": None}),
    ("set", {"key": "a", "value": "x", "samesite": "Lax"}),
    ("set", {"key": "a", "value": "x", "samesite": "STRICT"}),
    ("set", {"key": "a", "value": "x", "samesite": "none"}),
    ("set", {"key": "a", "value": "x", "samesite": "bad"}),
    ("set", {"key": "a", "value": "x", "max_age": 0}),
    ("set", {"key": "a", "value": "x", "max_age": -1}),
    ("set", {"key": "a", "value": "x", "expires": 3600}),
    ("set", {"key": "a", "value": "x", "expires": -86400}),
    ("set", {"key": "a", "value": "x", "expires": "Wed, 21 Oct 2015 07:28:00 GMT"}),
    ("set", {"key": "a", "value": "x", "expires": ""}),
    ("set", {"key": "a", "value": "x", "path": None}),
    ("set", {"key": "a", "value": "x", "path": ""}),
    ("set", {"key": "a", "value": "x", "path": "/api; x"}),
    ("set", {"key": "a", "value": "x", "path": "/x  ", "samesite": None}),
    ("set", {"key": "a", "value": "x", "path": "/x  "}),
    ("set", {"key": "a", "value": "x", "path": "/Ж"}),
    ("set", {"key": "a", "value": "x", "domain": "example.org"}),
    ("set", {"key": "a", "value": "x", "domain": ""}),
    ("set", {"key": "a", "value": "x", "domain": "d", "secure": True, "httponly": True,
             "max_age": 5, "expires": 5, "path": "/p", "samesite": "strict"}),
    ("set", {"key": "", "value": "x"}),
    ("set", {"key": "a b", "value": "x"}),
    ("set", {"key": "expires", "value": "x"}),
    ("set", {"key": "Path", "value": "x"}),
    ("set", {"key": "ключ", "value": "x"}),
    ("set", {"key": "a=b", "value": "x"}),
    ("set", {"key": "k!#$%&'*+-.^_`|~:", "value": "x"}),
]


def cookie_fixture() -> list[dict[str, Any]]:
    from starlette.responses import Response

    real_time = time.time
    time.time = lambda: NOW
    out = []
    try:
        for action, kwargs in COOKIE_CASES:
            response = Response()
            try:
                if action == "set":
                    response.set_cookie(**kwargs)
                else:
                    response.delete_cookie(**kwargs)
                result = {"value": latin1(response.raw_headers[-1][1]),
                          "name": latin1(response.raw_headers[-1][0])}
            except Exception as exc:  # noqa: BLE001 - recorded
                result = {"error": type(exc).__name__}
            out.append({"action": action, "args": kwargs, "now": NOW, **result})
    finally:
        time.time = real_time
    return out


# ---------- handlers.json ----------

LONG = "x" * 100
CRAFTED_ERRORS = [
    [],
    [{"type": "int_parsing", "loc": ("query", "day"), "msg": "m", "input": "x"}],
    [{"type": f"t{i}", "loc": ("query", f"p{i}"), "msg": "m"} for i in range(25)],
    [{"type": "missing", "loc": ("body", "a", 0, "b", 12, "c", 3), "msg": "m"}],
    [{"type": "string_too_long", "loc": ("body", LONG, "ж" * 90), "msg": "m"}],
    [{"type": "extra_forbidden", "loc": ("body", "😀" * 81, 'q"b\\c\n\x01\x7f '), "msg": "m"}],
    [{"type": "y" * 100, "loc": ("path", "id"), "msg": "m"}],
    [{"type": "тип", "loc": ("header", "Ключ"), "msg": "m"}],
    [{"type": "model_attributes_type", "loc": ("body",), "msg": "m"},
     {"type": "json_invalid", "loc": ("body", 17), "msg": "m"}],
]
INVALID_PATHS = ["/api/v1/schedule", "/telegram", "/telegram.html", "/admin", "/docs", "/",
                 "/api/client/me", "/api/admin/proxy"]


def handlers_fixture(main: Any) -> dict[str, Any]:
    from fastapi import APIRouter, Body, FastAPI, HTTPException, Query
    from fastapi.exceptions import RequestValidationError
    from pydantic import BaseModel, ConfigDict
    from starlette.requests import Request

    from app.client_api import PRIVATE_HEADERS, PrivateRoute
    from app.proxy import _ProxyAdminRoute

    def scope_of(path: str) -> dict[str, Any]:
        return {"type": "http", "method": "GET", "path": path, "raw_path": path.encode("utf-8"),
                "root_path": "", "query_string": b"", "headers": [], "scheme": "http",
                "server": ("127.0.0.1", 8080), "client": ("127.0.0.1", 50000)}

    crafted = []
    for errors in CRAFTED_ERRORS:
        for path in INVALID_PATHS:
            response = asyncio.run(main.invalid_request(Request(scope_of(path)),
                                                        RequestValidationError(errors)))
            crafted.append({"path": path,
                            "errors": [{"type": e["type"], "loc": list(e["loc"])} for e in errors],
                            "answer": response_parts(response)})

    class Item(BaseModel):
        model_config = ConfigDict(extra="forbid")
        b: int
        c: list[int] = []

    class Payload(BaseModel):
        model_config = ConfigDict(extra="forbid")
        a: list[Item]
        s: str

    captured: list[Any] = []

    async def capture(request: Any, exc: Any) -> Any:
        captured.append([{"type": e["type"], "loc": list(e["loc"])} for e in exc.errors()])
        return await main.invalid_request(request, exc)

    app = FastAPI()
    app.add_exception_handler(RequestValidationError, capture)

    @app.post("/api/v1/real/{n}")
    async def real(n: int, payload: Payload, q: Annotated[int, Query(ge=1, le=7)] = 1):  # noqa: ANN202
        return {}

    real_requests = [
        ("POST", "/api/v1/real/x", "q=0", b'{"a": [{"b": "z", "c": [1, "q"]}, 5], "s": 1, "zz": 2}',
         [("content-type", "application/json")]),
        ("POST", "/api/v1/real/1", "q=8&q=9", b"{}", [("content-type", "application/json")]),
        ("POST", "/api/v1/real/1", "", b'{"a": [], "s": "x"', [("content-type", "application/json")]),
    ]
    app.add_api_route("/telegram", real, methods=["POST"])
    real_requests.append(("POST", "/telegram", "n=1", b'{"a": 1}', [("content-type", "application/json")]))
    real_out = []
    for request in real_requests:
        captured.clear()
        answer = run(app, [request])[0]
        real_out.append({"path": request[1], "errors": captured[0] if captured else None,
                         "answer": answer})

    # PrivateRoute and _ProxyAdminRoute.
    private = APIRouter(route_class=PrivateRoute)
    proxy = APIRouter(route_class=_ProxyAdminRoute)
    raise_specs: list[tuple[int, Any, Any]] = [
        (404, "Не знайдено", None),
        (409, {"code": "watch_limit_reached", "message": "Перевищено"}, None),
        (503, {"code": "schedule_pending"}, {"Retry-After": "60"}),
        (429, "Забагато запитів", {"Retry-After": "60", "Cache-Control": "max-age=1"}),
        (401, "Потрібен токен", {"WWW-Authenticate": "Bearer", "pragma": "x", "X-A": "1"}),
        (204, "x", {"X-A": "1"}),
        (422, ["a", 1, None, 1.5], None),
        (500, None, None),
        (418, None, {"x-a": "1", "X-A": "2"}),
        (400, {"a": float("nan")}, None),
        (304, None, None),
        (205, None, None),
        (101, None, None),
    ]

    class Body(BaseModel):
        model_config = ConfigDict(extra="forbid")
        password: str

    @private.post("/p/body")
    async def private_body(body: Body):  # noqa: ANN202
        return {"ok": True}

    @private.get("/p/raise/{index}")
    async def private_raise(index: int):  # noqa: ANN202
        status, detail, headers = raise_specs[index]
        raise HTTPException(status, detail, headers=headers)

    @proxy.post("/x/body")
    async def proxy_body(body: Body):  # noqa: ANN202
        return {"ok": True}

    @proxy.get("/x/q")
    async def proxy_query(n: Annotated[int, Query()]):  # noqa: ANN202
        return {"ok": True}

    plain = FastAPI()
    plain.include_router(private)
    plain.include_router(proxy)

    @plain.get("/raise/{index}")
    async def plain_raise(index: int):  # noqa: ANN202
        status, detail, headers = raise_specs[index]
        raise HTTPException(status, detail, headers=headers)

    @plain.get("/raise-bad")
    async def raise_bad():  # noqa: ANN202
        raise HTTPException(599)

    json_header = [("content-type", "application/json")]
    route_requests = [
        ("POST", "/p/body", "", b'{"password": 1, "x": 2}', json_header),
        ("POST", "/p/body", "", b"", []),
        ("POST", "/x/body", "", b'{"password": "secret", "x": 2}', json_header),
        ("POST", "/x/body", "", b"{", json_header),
        ("GET", "/x/q", "n=abc", b"", []),
    ]
    route_requests += [("GET", f"/p/raise/{i}") for i in range(len(raise_specs))]
    route_requests += [("GET", f"/raise/{i}") for i in range(len(raise_specs))]
    route_requests.append(("GET", "/raise-bad"))
    routes_out = []
    for request in route_requests:
        routes_out.append({"request": [request[0], request[1]], "answer": run(plain, [request])[0]})
    specs = [{"status": s, "detail": json.dumps(d, ensure_ascii=False) if d is not None else None,
              "headers": None if h is None else [[k, v] for k, v in h.items()]}
             for s, d, h in raise_specs]

    # main.py's unhandled, with its log record.
    records: list[logging.LogRecord] = []

    class Keep(logging.Handler):
        def emit(self, record: logging.LogRecord) -> None:
            records.append(record)

    keep = Keep(level=logging.DEBUG)
    logging.getLogger("dtek.api").addHandler(keep)
    boom = FastAPI()
    boom.add_exception_handler(Exception, main.unhandled)

    async def fail():  # noqa: ANN202
        raise ValueError("boom")

    unhandled_paths = ["/api/x", "/telegram", "/telegram.html", "/admin/ж", "/api/a b", "/"]
    for path in unhandled_paths:
        boom.add_api_route(path, fail, methods=["GET"])
    formatter = logging.Formatter(_log_format())
    formatter.converter = time.gmtime
    unhandled = []
    try:
        for path in unhandled_paths:
            records.clear()
            answer = run(boom, [("GET", path)])[0]
            record = records[0]
            line = formatter.format(record)
            text = record.exc_text or ""
            unhandled.append({"path": path, "answer": answer, "levelname": record.levelname,
                              "levelno": record.levelno, "name": record.name,
                              "message": record.getMessage(), "created_ns": record.created_ns
                              if hasattr(record, "created_ns") else None,
                              "first_line": line.split("\n", 1)[0].split(" ", 2)[2],
                              "exc_first": (record.exc_text or "").split("\n")[0],
                              "exc_last": (record.exc_text or text).rstrip("\n").split("\n")[-1],
                              "records": len(records)})
    finally:
        logging.getLogger("dtek.api").removeHandler(keep)

    # The same answers through app.main's whole middleware stack.
    @main.app.get("/api/v1/__f3/q")
    async def f3_query(n: Annotated[int, Query(ge=1)]):  # noqa: ANN202
        return {"n": n}

    @main.app.get("/api/v1/__f3/boom")
    async def f3_boom():  # noqa: ANN202
        raise ValueError("boom")

    @main.app.get("/telegram/__f3")
    async def f3_telegram(n: Annotated[int, Query()]):  # noqa: ANN202
        return {"n": n}

    to_front(main.app, 3)
    host = [("host", "127.0.0.1:8080")]
    bearer = host + [("authorization", f"Bearer {hermetic.ADMIN_PASSWORD}")]
    stack_requests = [
        ("GET", "/api/v1/__f3/q", "n=0", b"", bearer),
        ("GET", "/api/v1/__f3/q", "n=x&m=1", b"", bearer),
        ("GET", "/api/v1/__f3/boom", "", b"", bearer),
        ("GET", "/telegram/__f3", "n=x", b"", bearer),
        ("GET", "/api/v1/schedule", "day=x", b"", host),
    ]
    stack = []
    for request in stack_requests:
        captured.clear()
        stack.append({"request": [request[0], request[1], request[2]], "answer": run(main.app, [request])[0]})
    return {"crafted": crafted, "real": real_out, "routes": routes_out, "specs": specs,
            "private_headers": [[k, v] for k, v in PRIVATE_HEADERS.items()],
            "unhandled": unhandled, "stack": stack}


def to_front(app: Any, count: int) -> None:
    """Move the last `count` routes (the probes just added) before every route of the app."""
    routes = app.router.routes
    moved = routes[-count:]
    del routes[-count:]
    routes[0:0] = moved


def _log_format() -> str:
    from app.logs import FORMAT
    return FORMAT


# ---------- response_depth.json ----------

DEPTH_KINDS = (("jsonable-async", 500, 1000), ("jsonable-sync", 500, 1000),
               ("render-async", 2500, 3100), ("render-sync", 2500, 3100),
               ("dump-async", 90, 110),
               ("jsonable-private", 500, 1000), ("render-private", 2500, 3100),
               ("jsonable-proxy", 500, 1000), ("render-proxy", 2500, 3100),
               ("jsonable-bootstrap", 500, 1000), ("render-bootstrap", 2500, 3100))


def add_depth_routes(main: Any) -> list[dict[str, Any]]:
    """Adds the response-depth probe routes to app.main (before every other route) and a handler
    on the `dtek.api` logger (and, from the request to /api/v1/__f3/boom on, on `uvicorn.error`);
    returns the list the handler fills with the records of that request's unhandled exception.
    launcher_depth.py calls it in the launcher's process before the launcher imports app.main."""
    from fastapi import APIRouter
    from starlette.responses import JSONResponse

    from app.client_api import PrivateRoute
    from app.fast_json import json_response
    from app.proxy import _ProxyAdminRoute

    @main.app.get("/api/v1/__f3/jsonable-async/{levels}")
    async def jsonable_async(levels: int):  # noqa: ANN202
        return nest(levels)

    @main.app.get("/api/v1/__f3/jsonable-sync/{levels}")
    def jsonable_sync(levels: int):  # noqa: ANN202
        return nest(levels)

    @main.app.get("/api/v1/__f3/render-async/{levels}")
    async def render_async(levels: int):  # noqa: ANN202
        return JSONResponse(nest(levels))

    @main.app.get("/api/v1/__f3/render-sync/{levels}")
    def render_sync(levels: int):  # noqa: ANN202
        return json_response(nest(levels))

    @main.app.get("/api/v1/__f3/dump-async/{levels}")
    async def dump_async(levels: int) -> dict[str, Any]:
        return {"v": nest(levels)}

    @main.app.get("/api/v1/__f3/boom")
    async def depth_boom():  # noqa: ANN202
        # The server configured logging after these routes were added (uvicorn's dictConfig
        # removes the handlers of its loggers): keep only this request's records, from here.
        records.clear()
        if keep not in logging.getLogger("uvicorn.error").handlers:
            logging.getLogger("uvicorn.error").addHandler(keep)
        raise ValueError("boom")

    # Defined inside create_bootstrap_router: taken from the app's own route table (GET only, so
    # its POST authentication never runs).
    BoundedBootstrapRoute = next(type(r) for r in main.app.routes
                                 if type(r).__name__ == "BoundedBootstrapRoute")
    classes = {"private": PrivateRoute, "proxy": _ProxyAdminRoute, "bootstrap": BoundedBootstrapRoute}
    added = 6
    for name, route_class in classes.items():
        router = APIRouter(route_class=route_class)

        async def jsonable_class(levels: int):  # noqa: ANN202
            return nest(levels)

        async def render_class(levels: int):  # noqa: ANN202
            return JSONResponse(nest(levels))

        router.add_api_route(f"/api/v1/__f3/jsonable-{name}/{{levels}}", jsonable_class, methods=["GET"])
        router.add_api_route(f"/api/v1/__f3/render-{name}/{{levels}}", render_class, methods=["GET"])
        main.app.include_router(router)
        added += 2
    to_front(main.app, added)
    records: list[dict[str, Any]] = []

    class Keep(logging.Handler):
        def emit(self, record: logging.LogRecord) -> None:
            if record.levelno < logging.ERROR:
                return  # uvicorn's start and stop lines (with the process id)
            records.append({"name": record.name, "levelname": record.levelname,
                            "message": record.getMessage(),
                            "exc_first": (record.exc_text or "").split("\n")[0]
                            if record.exc_text else _exc_first(record)})

    keep = Keep(level=logging.DEBUG)
    logging.getLogger("dtek.api").addHandler(keep)
    return records


def measure_depths(port: int, alive: Any) -> list[dict[str, Any]]:
    """For each probe route, the deepest list it writes and the first it answers with the
    original's 500 (a server on 127.0.0.1:port with add_depth_routes' routes), then one request
    to /api/v1/__f3/boom."""
    import http.client
    import socket

    deadline = time.monotonic() + 180
    while True:
        try:
            socket.create_connection(("127.0.0.1", port), timeout=1).close()
            break
        except OSError:
            if not alive() or time.monotonic() > deadline:
                raise SystemExit("the server did not start")
            time.sleep(0.1)

    def status(path: str) -> int:
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
        conn.request("GET", path, headers={"Authorization": f"Bearer {hermetic.ADMIN_PASSWORD}"})
        response = conn.getresponse()
        response.read()
        conn.close()
        return response.status

    paths = []
    for kind, low, high in DEPTH_KINDS:
        if status(f"/api/v1/__f3/{kind}/{low}") != 200 or status(f"/api/v1/__f3/{kind}/{high}") != 500:
            raise SystemExit(f"no boundary in {low}..{high} for {kind}")
        while low + 1 < high:
            middle = (low + high) // 2
            if status(f"/api/v1/__f3/{kind}/{middle}") == 500:
                high = middle
            else:
                low = middle
        paths.append({"path": kind, "accepted": low, "refused": high})
    status("/api/v1/__f3/boom")
    return paths


def launcher_paths() -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """measure_depths on the original as production starts it: launcher_depth.py (deploy/
    iis_launcher.py's main(), uvicorn 0.42 with httptools, Server.run in the main thread,
    lifespan on) in a hermetic child process with add_depth_routes' routes; its records."""
    import subprocess

    port = free_port()
    records_file = Path(tempfile.mkdtemp(prefix="response-depth-")) / "records.json"
    command = [sys.executable, "-I", "-B", "-u", "-X", "utf8", str(CRATE / "launcher_depth.py"), str(port),
               "--response-routes", str(records_file)]
    log = tempfile.TemporaryFile()
    child = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=log, stderr=log)
    try:
        paths = measure_depths(port, lambda: child.poll() is None)
    except BaseException:
        log.seek(0)
        sys.stderr.write(log.read().decode("utf-8", "replace")[-4000:])
        raise
    finally:
        child.stdin.close()
        try:
            child.wait(timeout=60)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()
        log.close()
    records = json.loads(records_file.read_text(encoding="utf-8"))
    shutil.rmtree(records_file.parent, ignore_errors=True)
    return paths, records


def free_port() -> int:
    import socket

    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


def depth_fixture(main: Any) -> dict[str, Any]:
    """The deepest list each response path of app.main writes before the original's 500 on
    127.0.0.1, asked with the admin bearer: "paths" as production starts the original
    (launcher_paths: deploy/iis_launcher.py), which fastapi-compat follows; "server_thread_paths"
    with uvicorn's Server.run in a worker thread of this process (httptools, proxy headers,
    lifespan off), as the first measurement was made; and from module code."""
    import threading

    import uvicorn

    paths, records = launcher_paths()
    add_depth_routes(main)
    port = free_port()
    config = uvicorn.Config(main.app, host="127.0.0.1", port=port, lifespan="off", http="httptools",
                            log_level="warning", access_log=False, server_header=False,
                            proxy_headers=True, forwarded_allow_ips="127.0.0.1")
    server = uvicorn.Server(config)
    thread = threading.Thread(target=server.run, daemon=True)
    thread.start()
    try:
        thread_paths = measure_depths(port, thread.is_alive)
    finally:
        server.should_exit = True
        thread.join(timeout=30)
    if thread.is_alive():
        raise SystemExit("uvicorn did not stop")
    out: dict[str, Any] = {"paths": paths, "records": records, "server_thread_paths": thread_paths}
    # From module code, for comparison: the levels json.dumps takes outside any server.
    low, high = 2800, 3100
    while low + 1 < high:
        middle = (low + high) // 2
        try:
            json.dumps(nest(middle), ensure_ascii=False, allow_nan=False, separators=(",", ":"))
            low = middle
        except RecursionError:
            high = middle
    out["module_render"] = {"accepted": low, "refused": high}
    return out


def _exc_first(record: logging.LogRecord) -> str:
    import traceback
    if not record.exc_info:
        return ""
    return "".join(traceback.format_exception(*record.exc_info)).split("\n")[0]


# ---------- main ----------

def main() -> None:
    hermetic_folder()
    check_versions()
    import app.main as main_module  # noqa: E402 - after the hermetic preamble
    OUT.mkdir(parents=True, exist_ok=True)

    def write(name: str, value: Any) -> None:
        if isinstance(value, list):
            lines = (json.dumps(item, ensure_ascii=False, separators=(",", ":")) for item in value)
            text = "[\n" + ",\n".join(lines) + "\n]\n"
        else:
            text = json.dumps(value, ensure_ascii=False, indent=1) + "\n"
        (OUT / name).write_text(text, encoding="utf-8", newline="\n")

    write("json.json", json_fixture() + [{"dump_depth": dump_depth_fixture()}])
    write("models.json", model_fixture())
    write("cookies.json", cookie_fixture())
    write("handlers.json", handlers_fixture(main_module))
    write("response_depth.json", depth_fixture(main_module))


if __name__ == "__main__":
    main()
