"""Harness seam of bot-store-rs (rust/notes/unit-playbook.md, section 3a): the exports `record`
calls in place of app/bot_api.py's own, which take a sqlite3 connection, a source object, a
request or a pydantic model, or are classes and context managers. Nothing under app/ changes.
The Rust twins are src/port.rs and harness/.

Import it only after rust/harness/hermetic.py's environment is applied and the working folder is
a temporary one (record-env/usercustomize.py does both before any module of app/ is imported);
_bot_api() checks the settings' database paths before the first use.

decode_catalog(data, kyiv)
    bot_api._decode_catalog(data, kyiv) with each frozenset as a sorted list and the settlements
    sorted; None stays None. record-env/bot_store_capture.py calls it for every call the tests
    of tests/test_bot_api.py make.

compat_case(case)
    bot_api.telegram_compat on the rows one call saw. case is {"building_heads": bool, "rows":
    {table: [row, ...]}, "key": [4 values], "projection": dict | None, "snapshot": dict | None}:
    a fresh in-memory sqlite3 database (rows as sqlite3.Row) gets app.address_db's
    address_street_responses and address_street_heads tables, and address_building_heads when
    building_heads, then the rows in the given order (bytes as {"$blob": hex}), then
    telegram_compat(conn, tuple(key), projection, snapshot) with the two dicts as given.
    record-env/bot_store_capture.py builds such a case from every call the tests make.

script(case)
    BotStore over a real AddressService on a fresh database. case is {"settings": {...},
    "sources": [...], "steps": [...]}:
      settings  Settings(**settings) built with the variables app/config.py reads removed from
                os.environ (config-rs's defaults) and the database paths inside the script's
                temporary folder; keys: integration_state_max_age_seconds,
                schedule_fallback_max_age_seconds, address_refresh_interval (numbers),
                group_lookup_enabled, address_subscriptions_only (bools)
      sources   Source(id, name, provider, region, url, adapter, enabled) each
    The database is db.Database(<folder>/power.db); the parent is the part of SourceService the
    service reads (rust/address-service-rs's twin has the same); the manager is
    AddressService(parent, clients={}, clock=lambda: 1000.0) (no client is ever called);
    bot_api._CATALOG_CACHE is cleared first. The auth object stands in for ServiceAuth:
    authorize_mutation(conn, client_id, token, scope) records ["authorize", client_id, scope] and
    raises PermissionError("Service permissions changed") unless the integration_clients row is
    enabled, its token_hash equals the token and scope is in json.loads(scopes).

    Steps, each a list [op, ...]; each gives {"ok": value} or {"error": "Class: message"}
    (an HTTPException is "HTTPException: <status> <detail code>"):
      ["exec", [[sql, params], ...]]   in db.transaction(): the rows of each statement (dicts)
      ["dump", [table, ...]]           {table: rows} (by rowid; the interest table by its key)
      ["store"]                        BotStore(manager, auth)
      ["context", client_id, token, scope, write, schedules]
                                       the sources store.context(...) yields, sorted
      ["user", client_id, token, telegram_id]
                                       in context(users:read): public_user(user(conn, id))
      ["link", client_id, token, telegram_id, subscription_id]
                                       in context(users:read): dict(link(conn, user, id, sources))
      ["view", client_id, token, telegram_id, subscription_id]
                                       in context(users:read): view(conn, user, link(...))
      ["list", client_id, token, telegram_id, offset, limit]
                                       the subscriptions route's page of views (one catalogue
                                       read per source): {"user", "subscriptions", "total",
                                       "next_offset"}
      ["create", client_id, token, telegram_id, body]
                                       in context(users:write, write=True): [status, result] of
                                       create(conn, user, BotSubscriptionCreate.model_construct(
                                       **body), sources); body has all six fields
      ["read_catalog", source_id]      read_catalog on db.snapshot_read(), sorted lists
      ["cache"]                        _CATALOG_CACHE as [source_id, kyiv, revision, hash], sorted
      ["compat", key, projection, snapshot]
                                       telegram_compat on db.snapshot_read() (dicts as given)
      ["guard_admin", [admin_managed, enabled, archived] | None]
      ["errors", class, message]       raise class(message) inside bot_errors()
    A malformed case raises TypeError("malformed case"), a malformed step TypeError("malformed
    step <n>"). The result is {"steps": [...], "calls": [...]}. In error texts the script's
    folder is written <tmp>.
"""
import json
import os
import re
import shutil
import sqlite3
import sys
import tempfile
from pathlib import Path


def _repo_root() -> Path:
    for base in (Path(__file__).resolve(), Path.cwd().resolve()):
        for folder in (base, *base.parents):
            if (folder / "app" / "bot_api.py").is_file():
                return folder
    raise RuntimeError("app/bot_api.py not found above " + __file__)


_ROOT = _repo_root()
if str(_ROOT) not in sys.path:
    sys.path.insert(0, str(_ROOT))

# The originals of the functions record-env/bot_store_capture.py wraps while the tests run.
_ORIGINAL = {}
_CHECKED = []
_CONFIG_PREFIXES = ("POWER_", "DTEK_", "KD_", "YASNO_", "PROXY_", "TELEGRAM_", "PLAYWRIGHT_")
SETTINGS_NUMBERS = ("integration_state_max_age_seconds", "schedule_fallback_max_age_seconds",
                    "address_refresh_interval")
SETTINGS_FLAGS = ("group_lookup_enabled", "address_subscriptions_only")
ERROR_CLASSES = ("KeyError", "ValueError", "PermissionError", "TypeError", "RuntimeError", "IndexError",
                 "ClientDisabled", "AddressLimitReached", "UnknownBuilding", "CursorExpired",
                 "GroupLookupError", "UndecodableValue", "OperationalError")


class Malformed(Exception):
    pass


def _check(condition):
    if not condition:
        raise Malformed


def _bot_api():
    from app import bot_api
    if not _CHECKED:
        from app.config import settings
        temp = Path(tempfile.gettempdir()).resolve()
        for path in (settings.db_path, settings.kd_db_path, settings.yasno_db_path):
            if not Path(path).resolve().is_relative_to(temp):
                raise SystemExit(f"a database path outside the temporary folder: {path}")
        _CHECKED.append(True)
    return bot_api


def _original(name):
    bot_api = _bot_api()
    return _ORIGINAL.get(name) or getattr(bot_api, name)


def decode_catalog(data, kyiv):
    catalog = _original("_decode_catalog")(data, kyiv)
    if catalog is None:
        return None
    return {city: sorted(catalog[city]) for city in sorted(catalog)}


def _is_int(value):
    return isinstance(value, int) and not isinstance(value, bool) and -2 ** 63 <= value < 2 ** 63


def _sql_value(value):
    if isinstance(value, dict):
        _check(set(value) == {"$blob"} and isinstance(value["$blob"], str))
        return bytes.fromhex(value["$blob"])
    _check(value is None or isinstance(value, (bool, float, str)) or _is_int(value))
    return value


def _row(value):
    _check(value is None or isinstance(value, dict))
    return None if value is None else {key: _sql_value(item) for key, item in value.items()}


def _schema(table):
    from app import address_db
    head = f"CREATE TABLE IF NOT EXISTS {table} ("
    found = [statement for statement in address_db._SCHEMA if statement.startswith(head)]
    _check(len(found) == 1)
    return found[0]


def _insert(conn, table, rows):
    _check(isinstance(rows, list))
    for row in rows:
        _check(isinstance(row, dict) and row and all(re.fullmatch("[a-z_]+", key) for key in row))
        marks = ",".join("?" * len(row))
        conn.execute(f"INSERT INTO {table} ({','.join(row)}) VALUES ({marks})",
                     [_sql_value(value) for value in row.values()])


COMPAT_TABLES = ("address_street_responses", "address_street_heads", "address_building_heads")


def compat_case(case):
    try:
        _check(isinstance(case, dict) and set(case) == {"building_heads", "rows", "key", "projection", "snapshot"})
        _check(isinstance(case["building_heads"], bool) and isinstance(case["rows"], dict))
        _check(isinstance(case["key"], list) and len(case["key"]) == 4)
        rows = case["rows"]
        _check(set(rows) <= set(COMPAT_TABLES) and (case["building_heads"] or COMPAT_TABLES[2] not in rows))
        conn = sqlite3.connect(":memory:")
        conn.row_factory = sqlite3.Row
        for table in COMPAT_TABLES:
            if table == COMPAT_TABLES[2] and not case["building_heads"]:
                continue
            conn.execute(_schema(table))
            try:
                _insert(conn, table, rows.get(table, []))
            except sqlite3.Error:
                raise Malformed
        key = tuple(_sql_value(value) for value in case["key"])
        projection, snapshot = _row(case["projection"]), _row(case["snapshot"])
    except Malformed:
        raise TypeError("malformed case") from None
    try:
        return _original("telegram_compat")(conn, key, projection, snapshot)
    finally:
        conn.close()


def _enc(value):
    if isinstance(value, bytes):
        return {"$hex": value.hex()}
    if isinstance(value, sqlite3.Row):
        out = {}
        for key in value.keys():
            out.setdefault(key, _enc(value[key]))
        return out
    if isinstance(value, dict):
        return {key: _enc(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [_enc(item) for item in value]
    if isinstance(value, (set, frozenset)):
        return [_enc(item) for item in sorted(value)]
    return value


def _scrub(text, folder):
    doubled = folder.replace(chr(92), chr(92) * 2)
    return text.replace(doubled, "<tmp>").replace(folder, "<tmp>")


class _Auth:
    def __init__(self):
        self.calls = []

    def authorize_mutation(self, conn, client_id, token, scope):
        self.calls.append(["authorize", client_id, scope])
        row = conn.execute("SELECT enabled,token_hash,scopes FROM integration_clients WHERE id=?",
                           (client_id,)).fetchone()
        if row is None or not row["enabled"] or row["token_hash"] != token or scope not in json.loads(row["scopes"]):
            raise PermissionError("Service permissions changed")


class _Parent:
    """The part of SourceService the address service reads."""

    def __init__(self, db, settings, sources):
        from app.fetchers import BrowserPool
        self.db, self.settings, self.sources, self.default_source = db, settings, sources, "dtek-kyiv"
        self.databases = {key: db.for_source(key) for key in self.sources}
        self.browsers = BrowserPool(settings)

    def source(self, source_id=None):
        return self.sources[source_id or self.default_source]

    def database(self, source_id=None):
        return self.databases[self.source(source_id).id]


def _settings(values, folder):
    from app.config import Settings
    _check(isinstance(values, dict))
    for key, value in values.items():
        if key in SETTINGS_NUMBERS:
            _check(isinstance(value, (int, float)) and not isinstance(value, bool))
        else:
            _check(key in SETTINGS_FLAGS and isinstance(value, bool))
    saved = {key: value for key, value in os.environ.items() if key.startswith(_CONFIG_PREFIXES)}
    for key in saved:
        del os.environ[key]
    try:
        return Settings(**values, db_path=str(Path(folder) / "power.db"), kd_db_path=str(Path(folder) / "kd.db"),
                        yasno_db_path=str(Path(folder) / "yasno.db"),
                        browser_state_dir=str(Path(folder) / "browser"))
    except ValueError:
        raise Malformed from None
    finally:
        os.environ.update(saved)


def _source(value):
    from app.sources import Source
    names = ("id", "name", "provider", "region", "url", "adapter")
    _check(isinstance(value, dict) and set(value) == {*names, "enabled"})
    _check(all(isinstance(value[name], str) for name in names) and isinstance(value["enabled"], bool))
    try:
        return Source(**value)
    except ValueError:
        raise Malformed from None


def _str(value):
    _check(isinstance(value, str))
    return value


def _body(value):
    names = ("source_id", "settlement", "street", "building", "label")
    _check(isinstance(value, dict) and set(value) == {*names, "enabled"})
    _check(all(isinstance(value[name], str) for name in names) and isinstance(value["enabled"], bool))
    return _bot_api().BotSubscriptionCreate.model_construct(**value)


def _error(name):
    import builtins
    from app import address_service, client_db, group_lookup, integration_db, journal_codec
    _check(name in ERROR_CLASSES)
    for module in (builtins, client_db, address_service, integration_db, group_lookup, journal_codec, sqlite3):
        if hasattr(module, name):
            return getattr(module, name)
    raise Malformed


class _Script:
    def __init__(self, case, folder):
        from app.address_service import AddressService
        from app.db import Database
        bot_api = _bot_api()
        _check(isinstance(case, dict) and set(case) == {"settings", "sources", "steps"})
        _check(isinstance(case["sources"], list) and isinstance(case["steps"], list))
        settings = _settings(case["settings"], folder)
        sources = {}
        for item in case["sources"]:
            source = _source(item)
            sources[source.id] = source
        self.bot_api = bot_api
        self.db = Database(Path(folder) / "power.db")
        self.manager = AddressService(_Parent(self.db, settings, sources), clients={}, clock=lambda: 1000.0)
        self.auth = _Auth()
        self.store = None
        bot_api._CATALOG_CACHE.clear()

    def within(self, args, scope, write, body):
        _check(self.store is not None and len(args) >= 2)
        with self.store.context(_str(args[0]), _str(args[1]), scope, write=write) as (conn, sources):
            return body(conn, sources)

    def exec(self, statements):
        _check(isinstance(statements, list))
        parsed = []
        for item in statements:
            _check(isinstance(item, list) and len(item) == 2 and isinstance(item[0], str) and isinstance(item[1], list))
            parsed.append((item[0], [_sql_value(param) for param in item[1]]))
        with self.db.transaction() as conn:
            return [[_enc(row) for row in conn.execute(sql, params).fetchall()] for sql, params in parsed]

    def step(self, op, args):
        store = self.store
        if op == "exec" and len(args) == 1:
            return self.exec(args[0])
        if op == "dump" and len(args) == 1:
            _check(isinstance(args[0], list))
            queries = []
            for table in args[0]:
                _check(isinstance(table, str) and re.fullmatch("[a-z_]+", table))
                order = "client_id,subscription_id" if table == "integration_telegram_interests" else "rowid"
                queries.append((table, [f"SELECT * FROM {table} ORDER BY {order}", []]))
            return dict(zip([t for t, _ in queries], self.exec([q for _, q in queries])))
        if op == "store" and not args:
            self.store = self.bot_api.BotStore(self.manager, self.auth)
            return None
        if op == "context" and len(args) == 5:
            _check(store is not None and isinstance(args[3], bool) and isinstance(args[4], bool))
            with store.context(_str(args[0]), _str(args[1]), _str(args[2]), write=args[3], schedules=args[4]) as (_, sources):
                return sorted(sources)
        if op == "user" and len(args) == 3:
            return self.within(args, "users:read", False,
                               lambda conn, _: store.public_user(store.user(conn, args[2])))
        if op in ("link", "view") and len(args) == 4:
            def body(conn, sources):
                user = store.user(conn, args[2])
                row = store.link(conn, user, args[3], sources)
                return row if op == "link" else store.view(conn, user, row)
            return self.within(args, "users:read", False, body)
        if op == "list" and len(args) == 5:
            offset, limit = args[3], args[4]
            _check(_is_int(offset) and _is_int(limit) and offset >= 0 and limit >= 0)

            def page(conn, sources):
                user = store.user(conn, args[2])
                links = [link for link in store.store._links(conn, user["id"]) if link["source_id"] in sources]
                catalogs = {}
                views = [store.view(conn, user, store.link(conn, user, link["id"], sources), catalogs)
                         for link in links[offset:offset + limit]]
                return {"user": store.public_user(user), "subscriptions": views, "total": len(links),
                        "next_offset": offset + limit if offset + limit < len(links) else None}
            return self.within(args, "users:read", False, page)
        if op == "create" and len(args) == 4:
            body = _body(args[3])

            def create(conn, sources):
                return list(store.create(conn, store.user(conn, args[2]), body, sources))
            return self.within(args, "users:write", True, create)
        if op == "read_catalog" and len(args) == 1:
            _check(isinstance(args[0], str) and args[0] in self.manager.parent.sources)
            with self.db.snapshot_read() as conn:
                catalog = self.bot_api.read_catalog(conn, self.manager.parent.sources[args[0]])
            return None if catalog is None else {city: sorted(catalog[city]) for city in sorted(catalog)}
        if op == "cache" and not args:
            return sorted([key[0], key[1], entry[0], entry[1]] for key, entry in self.bot_api._CATALOG_CACHE.items())
        if op == "compat" and len(args) == 3:
            _check(isinstance(args[0], list) and len(args[0]) == 4)
            key = tuple(_sql_value(value) for value in args[0])
            projection, snapshot = _row(args[1]), _row(args[2])
            with self.db.snapshot_read() as conn:
                return self.bot_api.telegram_compat(conn, key, projection, snapshot)
        if op == "guard_admin" and len(args) == 1:
            flags = args[0]
            _check(flags is None or isinstance(flags, list) and len(flags) == 3)
            physical = None if flags is None else dict(zip(("admin_managed", "enabled", "archived"),
                                                           map(_sql_value, flags)))
            return self.bot_api.BotStore.guard_admin(physical)
        if op == "errors" and len(args) == 2:
            error = _error(_str(args[0]))
            with self.bot_api.bot_errors():
                raise error(_str(args[1]))
        raise Malformed


def script(case):
    folder = tempfile.mkdtemp(prefix="bot-store-script-")
    runner = None
    try:
        try:
            runner = _Script(case, folder)
        except Malformed:
            raise TypeError("malformed case") from None
        from fastapi import HTTPException
        results = []
        for n, step in enumerate(case["steps"]):
            try:
                _check(isinstance(step, list) and step and isinstance(step[0], str))
                value = runner.step(step[0], step[1:])
                results.append({"ok": _enc(value)})
            except Malformed:
                raise TypeError(f"malformed step {n}") from None
            except HTTPException as exc:
                results.append({"error": f"HTTPException: {exc.status_code} {exc.detail['code']}"})
            except Exception as exc:  # noqa: BLE001 - the error is the step's result
                results.append({"error": _scrub(f"{type(exc).__name__}: {exc}", folder)})
        return {"steps": results, "calls": runner.auth.calls}
    finally:
        if runner is not None:
            runner.db.close()
        shutil.rmtree(folder, ignore_errors=True)
