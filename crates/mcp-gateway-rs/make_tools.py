"""Writes src/port/tools.json: app/mcp_server.py's TOOLS (the tool definitions of a full account), in
their order and with their texts, for port::api::tools(). Run from anywhere: `python make_tools.py`.

Before the first import of app/ it applies rust/harness/hermetic.py's environment on a fresh temporary
folder, moves into it and installs the network guard (rust/notes/unit-playbook.md, section 10), and it
checks that the settings' database paths are inside that folder.
"""
import atexit
import importlib.util
import json
import os
import shutil
import sys
import tempfile
from pathlib import Path

CRATE = Path(__file__).resolve().parent
REPO = CRATE.parents[1]


def _hermetic() -> Path:
    spec = importlib.util.spec_from_file_location("hermetic", REPO / "rust" / "harness" / "hermetic.py")
    hermetic = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(hermetic)
    folder = Path(tempfile.mkdtemp(prefix="mcp-gateway-tools-")).resolve()
    hermetic.apply(hermetic.environment(folder))
    os.chdir(folder)
    hermetic.install_network_guard()
    atexit.register(_remove, folder)
    return folder


def _remove(folder: Path) -> None:
    import gc
    import sqlite3

    for obj in gc.get_objects():
        if isinstance(obj, sqlite3.Connection):
            try:
                obj.close()
            except Exception:  # noqa: BLE001
                pass
    os.chdir(tempfile.gettempdir())
    shutil.rmtree(folder, ignore_errors=True)


def main() -> None:
    folder = _hermetic()
    sys.path.insert(0, str(REPO))
    from app.config import settings

    for path in (settings.db_path, settings.kd_db_path, settings.yasno_db_path):
        if not Path(path).resolve().is_relative_to(folder):
            raise SystemExit(f"a database path outside the temporary folder: {path}")
    from app import mcp_server

    text = json.dumps(mcp_server.TOOLS, ensure_ascii=False, indent=1) + "\n"
    (CRATE / "src" / "port" / "tools.json").write_bytes(text.encode("utf-8"))
    print(f"{len(mcp_server.TOOLS)} tools written")


main()
