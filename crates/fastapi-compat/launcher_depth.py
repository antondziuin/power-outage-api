"""The original as production starts it, for make_fixtures.py's depth.json: `python -I -B -u -X utf8
launcher_depth.py <port>` runs deploy/iis_launcher.py's own main() (argparse, run_server,
IisServer with its windows_accept guard, uvicorn.Server.run in the main thread, lifespan on, as
prepare_iis.py's web.config starts `python -I -B -u -X utf8 deploy\\iis_launcher.py --config ...`).

Only what would leave the hermetic folder is replaced: load_configuration (the release's
deployment-env.json; here the temporary folder and no variable), apply_environment (it would
remove the harness environment) and http_platform_port (IIS's HTTP_PLATFORM_PORT; here the port
given). rust/harness/hermetic.py's environment and network guard are applied first, the working
folder is a fresh temporary folder, and app.config's paths are checked to be inside it before
anything else of app/ is imported (make_fixtures.hermetic_folder). POWER_ENVIRONMENT stays unset,
so no IIS health watch starts. main() is called from this module's top level, as
iis_launcher.py's `raise SystemExit(main())` calls it, so the C stack under the event loop is the
launcher's. Closing stdin stops the server (should_exit), and the lifespan shuts down.

`python ... launcher_depth.py <port> --response-routes <records.json>` (make_response_fixtures.py's
response_depth.json) also adds that script's response-depth probe routes to app.main before the
launcher imports it (make_response_fixtures.add_depth_routes) and, once the server has stopped,
writes the `dtek.api` and `uvicorn.error` log records they produced to <records.json>.
"""
import sys
import threading
from pathlib import Path

CRATE = Path(__file__).resolve().parent
REPO = CRATE.parent.parent
# -I leaves the script's folder off sys.path; the launcher inserts the release folder itself.
sys.path.insert(0, str(REPO))
sys.path.insert(0, str(CRATE))
sys.dont_write_bytecode = True

import make_fixtures  # noqa: E402 - imports hermetic only, nothing of app/

PORT = int(sys.argv[1])
RESPONSE_ROUTES = sys.argv[2:3] == ["--response-routes"]
FOLDER = make_fixtures.hermetic_folder()

import deploy.iis_launcher as launcher  # noqa: E402 - after the hermetic preamble

RECORDS = []
if RESPONSE_ROUTES:
    import app.main as main_module  # noqa: E402 - after the hermetic preamble
    import make_response_fixtures  # noqa: E402 - imports hermetic only

    RECORDS = make_response_fixtures.add_depth_routes(main_module)

SERVERS = []
_create_server = launcher.create_server


def create_server(config):
    server = _create_server(config)
    SERVERS.append(server)
    return server


def stop_on_eof():
    sys.stdin.read()
    for server in SERVERS:
        server.should_exit = True


launcher.load_configuration = lambda path: (FOLDER, {})
launcher.apply_environment = lambda variables, environ=None: None
launcher.http_platform_port = lambda environ=None: PORT
launcher.create_server = create_server
threading.Thread(target=stop_on_eof, daemon=True).start()

try:
    raise SystemExit(launcher.main(["--config", str(FOLDER / launcher.CONFIG_NAME)]))
finally:
    if RESPONSE_ROUTES:
        import json

        Path(sys.argv[3]).write_text(json.dumps(RECORDS, ensure_ascii=False), encoding="utf-8")
