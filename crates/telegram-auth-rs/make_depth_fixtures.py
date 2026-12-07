"""Writes tests/fixtures/depth.json: where validate_init_data's json.loads of the `user` field
stops, called from module code and from a `def` endpoint as FastAPI runs it.

Run from the crate folder with the CPython the recordings use: `python make_depth_fixtures.py`.

The client login (app/client_api.py `login`) is a `def` endpoint: FastAPI's
run_endpoint_function calls it through starlette.concurrency.run_in_threadpool, so it runs in
one of anyio's worker threads, and json.loads there has fewer C recursion levels left than when
module code calls it (the recordings of this crate). Each row is a signed initData whose `user`
value is `outer_pre + pre * n + mid + post * n + outer_post`, unencoded (parse_qsl leaves [ ] { } " : , as they are, so
a deep value fits the 8192 bytes), and the outcome of validate_init_data called directly
("module") and from a def endpoint through run_in_threadpool ("thread"): "ok <id>" or the
TelegramAuthError message. `thread_depth` is the deepest list nesting the thread decodes.

The script applies rust/harness/hermetic.py's environment and works in a temporary folder before
it imports app/ (only app.telegram_auth is imported; nothing is read or written).
"""
import atexit
import hashlib
import hmac
import json
import os
import shutil
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(ROOT / "rust" / "harness"))
sys.path.insert(0, str(ROOT))
sys.dont_write_bytecode = True

import hermetic  # noqa: E402

NOW = 1_795_000_000
TOKEN = hermetic.TELEGRAM_BOT_TOKEN
# name: (outer_pre, pre, mid, post, outer_post); the value is
# outer_pre + pre * n + mid + post * n + outer_post.
USER = '{"id":100000001,"x":'
SHAPES = {
    "lists": ("", "[", "", "]", ""),
    "user_lists": (USER, "[", "", "]", "}"),
    "user_lists_empty_object": (USER, "[", "{}", "]", "}"),
    "lists_empty_object": ("", "[", "{}", "]", ""),
    "lists_object": ("", "[", '{"id":1}', "]", ""),
    "lists_repeated_key": ("", "[", '{"a":1,"a":2}', "]", ""),
    "lists_nan": ("", "[", "NaN", "]", ""),
    "user_lists_nan": (USER, "[", "NaN", "]", "}"),
    "lists_infinity": ("", "[", "-Infinity", "]", ""),
    "lists_bad_value": ("", "[", "x", "]", ""),
    "lists_trailing_comma": ("", "[", "[1,]", "]", ""),
}
RANGE = range(2986, 3001)


def hermetic_folder() -> Path:
    if any(name == "app" or name.startswith("app.") for name in sys.modules):
        raise SystemExit("app/ was imported before the hermetic environment was applied")
    folder = Path(tempfile.mkdtemp(prefix="telegram-auth-depth-")).resolve()
    atexit.register(lambda: (os.chdir(folder.parent), shutil.rmtree(folder, ignore_errors=True)))
    hermetic.apply(hermetic.environment(folder))
    os.chdir(folder)
    hermetic.install_network_guard()
    from app.config import settings
    for path in (settings.db_path, settings.kd_db_path, settings.yasno_db_path):
        if not Path(path).resolve().is_relative_to(folder):
            raise SystemExit(f"a database path outside the temporary folder: {path}")
    return folder


def init_data(user: str) -> str:
    fields = {"auth_date": str(NOW), "user": user}
    check = "\n".join(f"{key}={fields[key]}" for key in sorted(fields))
    secret = hmac.new(b"WebAppData", TOKEN.encode(), hashlib.sha256).digest()
    digest = hmac.new(secret, check.encode(), hashlib.sha256).hexdigest()
    return "&".join(f"{key}={value}" for key, value in fields.items()) + "&hash=" + digest


def main() -> None:
    hermetic_folder()
    import anyio  # noqa: E402
    from starlette.concurrency import run_in_threadpool  # noqa: E402

    from app.telegram_auth import TelegramAuthError, validate_init_data  # noqa: E402

    def outcome(call):
        try:
            return f"ok {call()['id']}"
        except TelegramAuthError as exc:
            return str(exc)

    def endpoint(text):
        """A def endpoint as client_api's login calls validate_init_data."""
        return outcome(lambda: validate_init_data(text, TOKEN, now=NOW))

    async def threaded(texts):
        # FastAPI's run_endpoint_function: run_in_threadpool(dependant.call, **values).
        return [await run_in_threadpool(endpoint, text=text) for text in texts]

    rows = []
    for name, (outer_pre, pre, mid, post, outer_post) in SHAPES.items():
        texts = [init_data(outer_pre + pre * n + mid + post * n + outer_post) for n in RANGE]
        module = [endpoint(text) for text in texts]
        thread = anyio.run(threaded, texts)
        for n, text, m, t in zip(RANGE, texts, module, thread):
            if len(text.encode()) > 8192:
                raise SystemExit(f"{name} {n}: initData over 8192 bytes")
            rows.append({"shape": name, "n": n, "module": m, "thread": t})
    deepest = max(row["n"] for row in rows
                  if row["shape"] == "lists" and row["thread"] != "Некоректний користувач Telegram")
    out = {"python": sys.version.split()[0], "now": NOW, "shapes": SHAPES, "thread_depth": deepest,
           "rows": rows}
    target = HERE / "tests" / "fixtures" / "depth.json"
    target.parent.mkdir(exist_ok=True)
    target.write_text(json.dumps(out, ensure_ascii=False, indent=1) + "\n", encoding="utf-8", newline="\n")
    print(f"thread_depth {deepest}; {len(rows)} rows -> {target}")


if __name__ == "__main__":
    main()
