"""Behaviour of deploy/setup-local.sh with a throwaway HOME, stub binaries
that log their arguments (mem0ri4n, mem0ri4n-connect, llama-server,
systemctl, launchctl, uname) and a small HTTP server in place of the real
mem0ri4n server, so the health wait and the key check run real curl calls.

Run: python3 deploy/test_setup_local.py
"""
import hashlib
import http.server
import json
import os
import re
import shutil
import stat
import subprocess
import tempfile
import threading
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
SETUP = os.path.join(HERE, "setup-local.sh")
TARGET_DIR = os.environ.get("CARGO_TARGET_DIR") or os.path.join(ROOT, "target")

LOGGING_STUB = '#!/bin/sh\nprintf "%s\\n" "$*" >> "$STUB_LOG/{name}.log"\n'
STUBS = {
    "mem0ri4n": LOGGING_STUB,
    "llama-server": LOGGING_STUB,
    # `is-active` (not logged) says the unit runs unless FAKE_INACTIVE is set.
    "systemctl": ('#!/bin/sh\nif [ "$2" = is-active ]; then\n'
                  '    [ -n "${FAKE_INACTIVE:-}" ] || { echo active; exit 0; }\n'
                  '    echo inactive; exit 3\nfi\n'
                  'printf "%s\\n" "$*" >> "$STUB_LOG/{name}.log"\n'
                  '[ "$2" != restart ] || [ -z "${FAKE_RESTART_FAIL:-}" ] || exit 1\n'),
    "mem0ri4n-connect": LOGGING_STUB + 'echo "stub status"\n',
    # `launchctl print` says the label is loaded only with FAKE_LOADED=0.
    # After `bootout` it stays loaded for FAKE_UNLOAD_POLLS more prints, as
    # launchd unloads in the background, and `bootstrap` fails with error 5
    # until then, as on a real Mac.
    "launchctl": LOGGING_STUB + (
        'case $1 in\n'
        '    bootstrap) label=${3##*/}; label=${label%.plist} ;;\n'
        '    kickstart) label=${3##*/} ;;\n'
        '    *) label=${2##*/} ;;\n'
        'esac\n'
        'out=$STUB_LOG/launchctl.out.$label\n'
        'case $1 in\n'
        '    print)\n'
        '        [ -f "$out" ] || exit "${FAKE_LOADED:-1}"\n'
        '        n=$(cat "$out")\n'
        '        [ "$n" -gt 0 ] || exit 113\n'
        '        echo $((n - 1)) > "$out" ;;\n'
        '    bootout) echo "${FAKE_UNLOAD_POLLS:-0}" > "$out" ;;\n'
        '    bootstrap)\n'
        '        if [ -f "$out" ] && [ "$(cat "$out")" -gt 0 ]; then\n'
        '            echo "Bootstrap failed: 5: Input/output error" >&2; exit 5\n'
        '        fi\n'
        '        rm -f "$out" ;;\n'
        '    kickstart) [ -z "${FAKE_KICKSTART_FAIL:-}" ] || exit 1 ;;\n'
        'esac\n'),
    "uname": '#!/bin/sh\necho "$FAKE_UNAME"\n',
}
SCRUB = ("MEM0RI4N_", "CLAUDE_PLUGIN_", "XDG_", "EMBED", "OPENAI_")


def script(path, text):
    with open(path, "w") as f:
        f.write(text)
    os.chmod(path, 0o755)


def sha256_text(s):
    return hashlib.sha256(s.encode()).hexdigest()


def mode(path):
    return stat.S_IMODE(os.stat(path).st_mode)


class FakeServer:
    """/health answers 200; /mcp accepts a key whose sha256 is in the
    MEM0RI4N_KEYS line of the settings file, as the real server does."""

    def __init__(self, env_file):
        self.keys_seen = []
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                self.send_response(200 if self.path == "/health" else 404)
                self.end_headers()
                self.wfile.write(b'{"status":"ok"}')

            def do_POST(self):
                body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                key = self.headers.get("x-api-key", "")
                outer.keys_seen.append(key)
                with open(env_file) as f:
                    spec = re.search(r"^MEM0RI4N_KEYS='([^']*)'$", f.read(), re.M).group(1)
                want = {e.split(":")[0] for e in spec.split(";")}
                call = json.loads(body)
                ok = (self.path == "/mcp" and sha256_text(key) in want
                      and call["params"]["arguments"] == {"operation": "list", "limit": 1})
                self.send_response(200 if ok else 401)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                if ok:
                    self.wfile.write(b'{"jsonrpc":"2.0","id":1,"result":{"content":[]}}')

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.httpd.server_address[1]
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def stop(self):
        self.httpd.shutdown()
        self.httpd.server_close()


class SetupLocalTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="mem0ri4n-setup-")
        self.home = os.path.join(self.tmp, "home")
        self.bindir = os.path.join(self.tmp, "bin")
        self.logs = os.path.join(self.tmp, "logs")
        for d in (self.home, self.bindir, self.logs):
            os.makedirs(d)
        for name, text in STUBS.items():
            script(os.path.join(self.bindir, name), text.replace("{name}", name))
        model = os.path.join(self.tmp, "model.gguf")
        with open(model, "wb") as f:
            f.write(b"tiny model")
        with open(model, "rb") as f:
            model_sha = hashlib.sha256(f.read()).hexdigest()
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(SCRUB)}
        self.env.update(
            HOME=self.home,
            PATH=self.bindir + os.pathsep + "/usr/bin:/bin",
            STUB_LOG=self.logs,
            FAKE_UNAME="Linux",
            EMBED_MODEL_URL="file://" + model,
            EMBED_MODEL_SHA256=model_sha,
            MEM0RI4N_SETUP_WAIT="3",
        )
        self.env_file = os.path.join(self.home, ".config", "mem0ri4n", "server.env")
        self.units = os.path.join(self.home, ".config", "systemd", "user")
        self.model = os.path.join(self.home, ".local", "share", "mem0ri4n", "embed",
                                  "nomic-embed-text-v1.5.Q8_0.gguf")
        self.server = None

    def tearDown(self):
        if self.server:
            self.server.stop()
        shutil.rmtree(self.tmp, ignore_errors=True)

    def serve(self):
        self.server = FakeServer(self.env_file)
        return str(self.server.port)

    def setup(self, *args, **env):
        return subprocess.run(
            ["sh", SETUP, *args], env=dict(self.env, **env), stdin=subprocess.DEVNULL,
            capture_output=True, text=True, timeout=60, check=False,
        )

    def ok(self, *args, **env):
        p = self.setup(*args, **env)
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
        return p

    def stub_log(self, name):
        path = os.path.join(self.logs, name + ".log")
        if not os.path.exists(path):
            return []
        with open(path) as f:
            return f.read().splitlines()

    def read(self, path):
        with open(path) as f:
            return f.read()

    def local_key(self):
        text = self.read(self.env_file)
        return re.search(r"^#MEM0RI4N_LOCAL_KEY=(\S+)$", text, re.M).group(1)

    def test_print_shows_the_files_and_changes_nothing(self):
        p = self.ok("--print", "--harness", "codex")
        self.assertEqual(os.listdir(self.home), [])
        self.assertEqual(self.stub_log("systemctl"), [])
        self.assertIn("MEM0RI4N_KEYS='<sha256 of the key>:w=me'", p.stdout)
        self.assertIn("MEM0RI4N_KEY=<hidden key>", p.stdout)
        self.assertIn("mem0ri4n-embedder.service (mode 644)", p.stdout)
        self.assertIn("would run: systemctl --user daemon-reload", p.stdout)
        self.assertNotRegex(p.stdout, r"[0-9a-f]{64}:w=me")

    def test_no_services_writes_a_private_settings_file(self):
        p = self.ok("--no-services")
        self.assertEqual(mode(self.env_file), 0o600)
        self.assertEqual(mode(os.path.dirname(self.env_file)), 0o700)
        text = self.read(self.env_file)
        key = self.local_key()
        self.assertIn(f"MEM0RI4N_KEYS='{sha256_text(key)}:w=me'\n", text)
        db = os.path.join(self.home, ".local", "share", "mem0ri4n", "mem0ri4n.db")
        for line in ("MEM0RI4N_BIND='127.0.0.1'", "MEM0RI4N_PORT='3000'",
                     f"MEM0RI4N_DB_PATH='{db}'", "EMBEDDING_PROVIDER=openai-compatible",
                     "OPENAI_BASE_URL=http://127.0.0.1:8080/v1",
                     "EMBEDDING_DOC_PREFIX='search_document: '"):
            self.assertIn(line + "\n", text)
        self.assertTrue(os.path.exists(self.model))
        self.assertFalse(os.path.exists(self.units))
        self.assertIn("start by hand", p.stdout)
        self.assertNotIn(key, p.stdout + p.stderr)
        # The file must also load in sh with the server's names.
        out = subprocess.run(
            ["sh", "-c", 'set -a; . "$1"; '
             'echo "$MEM0RI4N_PORT|$EMBEDDING_QUERY_PREFIX|${MEM0RI4N_LOCAL_KEY:-}"',
             "sh", self.env_file], capture_output=True, text=True, check=True).stdout
        self.assertEqual(out, "3000|search_query: |\n")

    def test_a_second_run_reuses_the_key_and_changes_nothing(self):
        self.ok("--no-services")
        key = self.local_key()
        p = self.ok("--no-services")
        self.assertEqual(self.local_key(), key)
        self.assertIn("reusing the key", p.stdout)
        self.assertIn("unchanged: " + self.env_file, p.stdout)
        p = self.ok("--no-services", "--port", "3111")
        self.assertEqual(self.local_key(), key)
        self.assertIn("MEM0RI4N_PORT='3111'", self.read(self.env_file))

    def test_linux_units_start_and_the_codex_connect_file_works(self):
        port = self.serve()
        p = self.ok("--port", port, "--harness", "codex")
        llama = os.path.join(self.bindir, "llama-server")
        embedder = self.read(os.path.join(self.units, "mem0ri4n-embedder.service"))
        self.assertIn(f"Environment=EMBED_BINARY={llama}\n", embedder)
        self.assertIn(f"Environment=EMBED_MODEL={self.model}\n", embedder)
        self.assertIn("Environment=EMBED_GPU_LAYERS=auto\n", embedder)
        self.assertIn(f"ExecStart=/bin/sh {HERE}/embedder/run-embedder.sh start\n", embedder)
        self.assertIn("Restart=on-failure\n", embedder)
        server = self.read(os.path.join(self.units, "mem0ri4n.service"))
        for line in ("Wants=mem0ri4n-embedder.service", "After=mem0ri4n-embedder.service",
                     f"EnvironmentFile={self.env_file}",
                     f"ExecStart={os.path.join(self.bindir, 'mem0ri4n')}",
                     "Restart=on-failure", "WantedBy=default.target"):
            self.assertIn(line + "\n", server)
        self.assertEqual(mode(os.path.join(self.units, "mem0ri4n.service")), 0o644)
        both = "mem0ri4n-embedder.service mem0ri4n.service"
        self.assertEqual(self.stub_log("systemctl"), [
            "--user daemon-reload", f"--user enable {both}", f"--user restart {both}"])
        key = self.local_key()
        self.assertEqual(self.server.keys_seen, [key])
        self.assertIn("key check: the key reads scope me", p.stdout)
        connect = os.path.join(self.home, ".config", "mem0ri4n", "codex.env")
        self.assertEqual(mode(connect), 0o600)
        self.assertEqual(self.read(connect), (
            "# mem0ri4n connect file. Holds API keys: keep it mode 600.\n"
            "MEM0RI4N_MODE=personal\n"
            f"MEM0RI4N_URL=http://127.0.0.1:{port}/mcp\n"
            f"MEM0RI4N_KEY={key}\n"))
        self.assertEqual(self.stub_log("mem0ri4n-connect"),
                         [f"status --harness codex --file {connect}"])
        self.assertNotIn(key, p.stdout + p.stderr)
        # Nothing changed: start, no restart.
        self.ok("--port", port, "--harness", "codex")
        self.assertEqual(self.stub_log("systemctl")[3:], [
            "--user daemon-reload", f"--user enable {both}", f"--user start {both}"])

    def test_macos_agents_load_through_launchctl(self):
        port = self.serve()
        p = self.ok("--port", port, FAKE_UNAME="Darwin", FAKE_LOADED="0")
        agents = os.path.join(self.home, "Library", "LaunchAgents")
        server = self.read(os.path.join(agents, "io.github.mem0ri4n.server.plist"))
        wrapper = os.path.join(self.home, ".local", "share", "mem0ri4n", "run-server.sh")
        self.assertIn("<string>io.github.mem0ri4n.server</string>", server)
        self.assertIn(f"<string>{wrapper}</string>", server)
        self.assertIn("<key>SuccessfulExit</key><false/>", server)
        embedder = self.read(os.path.join(agents, "io.github.mem0ri4n.embedder.plist"))
        self.assertIn("<key>EMBED_GPU_LAYERS</key><string>auto</string>", embedder)
        self.assertIn(f"<key>EMBED_BINARY</key><string>{self.bindir}/llama-server</string>",
                      embedder)
        self.assertIn(f"<string>{HERE}/embedder/run-embedder.sh</string>", embedder)
        self.assertIn(f". {self.env_file}\n", self.read(wrapper))
        self.assertFalse(os.path.exists(self.units))
        uid = os.getuid()
        log = self.stub_log("launchctl")
        for label in ("io.github.mem0ri4n.embedder", "io.github.mem0ri4n.server"):
            self.assertIn(f"bootstrap gui/{uid} {agents}/{label}.plist", log)
        self.assertIn("key check", p.stdout)
        p = self.ok("--uninstall", FAKE_UNAME="Darwin")
        self.assertFalse(os.path.exists(os.path.join(agents, "io.github.mem0ri4n.server.plist")))
        self.assertTrue(os.path.exists(self.env_file))
        self.assertIn(f"bootout gui/{uid}/io.github.mem0ri4n.server", self.stub_log("launchctl"))

    def test_an_existing_embedder_needs_no_llama_server_or_model(self):
        os.remove(os.path.join(self.bindir, "llama-server"))
        port = self.serve()
        self.ok("--port", port, "--embedder-url", "http://127.0.0.1:9999/v1")
        text = self.read(self.env_file)
        self.assertIn("OPENAI_BASE_URL='http://127.0.0.1:9999/v1'\n", text)
        self.assertNotIn("8080", text)
        self.assertIn("EMBEDDING_MODEL=nomic-embed-text\n", text)
        self.assertFalse(os.path.exists(self.model))
        self.assertFalse(os.path.exists(os.path.join(self.units, "mem0ri4n-embedder.service")))
        self.assertNotIn("Wants=", self.read(os.path.join(self.units, "mem0ri4n.service")))
        self.assertIn("--user enable mem0ri4n.service", self.stub_log("systemctl"))

    def test_claude_writes_its_config_file_and_keeps_team_settings(self):
        # Not the plugin data folder, which removing the marketplace deletes.
        connect = os.path.join(self.home, ".config", "mem0ri4n", "claude.env")
        os.makedirs(os.path.dirname(connect), exist_ok=True)
        with open(connect, "w") as f:
            f.write("MEM0RI4N_MODE=both\nMEM0RI4N_URL=http://old/mcp\nMEM0RI4N_KEY=old\n"
                    "MEM0RI4N_TEAM_URL=http://team.example/mcp\nMEM0RI4N_TEAM_KEY=tk1\n"
                    "MEM0RI4N_TEAM_LABEL=acme\n")
        self.ok("--no-services", "--harness", "claude",
                CLAUDE_PLUGIN_DATA=os.path.join(self.tmp, "plugin-data"))
        self.assertFalse(os.path.exists(os.path.join(self.tmp, "plugin-data")))
        self.assertEqual(mode(connect), 0o600)
        self.assertEqual(self.read(connect), (
            "# mem0ri4n connect file. Holds API keys: keep it mode 600.\n"
            "MEM0RI4N_MODE=both\n"
            "MEM0RI4N_URL=http://127.0.0.1:3000/mcp\n"
            f"MEM0RI4N_KEY={self.local_key()}\n"
            "MEM0RI4N_TEAM_URL=http://team.example/mcp\nMEM0RI4N_TEAM_KEY=tk1\n"
            "MEM0RI4N_TEAM_LABEL=acme\n"))

    def test_a_rerun_keeps_connect_lines_it_does_not_set(self):
        connect = os.path.join(self.tmp, "plugin-data", "mem0ri4n.env")
        os.makedirs(os.path.dirname(connect))
        with open(connect, "w") as f:
            f.write("# mem0ri4n connect file. Holds API keys: keep it mode 600.\n"
                    "MEM0RI4N_MODE=personal\n"
                    "MEM0RI4N_URL = \"http://old/mcp\"\n"
                    "MEM0RI4N_KEY=old-key\n"
                    "# my scopes\n"
                    "MEM0RI4N_RECALL_SCOPES=me,shared-x1\n"
                    "export MEM0RI4N_TOOLS_SCOPES='me,tools-y2'\n")
        args = ("--no-services", "--harness", "claude", "--connect-file", connect)
        p = self.ok(*args)
        self.assertEqual(self.read(connect), (
            "# mem0ri4n connect file. Holds API keys: keep it mode 600.\n"
            "MEM0RI4N_MODE=personal\n"
            "MEM0RI4N_URL=http://127.0.0.1:3000/mcp\n"
            f"MEM0RI4N_KEY={self.local_key()}\n"
            "# my scopes\n"
            "MEM0RI4N_RECALL_SCOPES=me,shared-x1\n"
            "export MEM0RI4N_TOOLS_SCOPES='me,tools-y2'\n"))
        for name in ("MEM0RI4N_RECALL_SCOPES", "MEM0RI4N_TOOLS_SCOPES"):
            self.assertIn(f"connect file: keeping {name} from", p.stdout)
        self.assertNotIn("shared-x1", p.stdout + p.stderr)
        self.assertNotIn("tools-y2", p.stdout + p.stderr)
        p = self.ok(*args)
        self.assertIn("unchanged: " + connect, p.stdout)
        p = self.ok("--print", *args)
        self.assertIn("MEM0RI4N_TOOLS_SCOPES=<kept value hidden>", p.stdout)
        self.assertNotIn("tools-y2", p.stdout + p.stderr)

    def change_stub(self, name):
        with open(os.path.join(self.bindir, name), "a") as f:
            f.write("# a new build\n")

    def test_a_replaced_binary_restarts_the_linux_units(self):
        port = self.serve()
        both = "mem0ri4n-embedder.service mem0ri4n.service"
        self.ok("--port", port)
        p = self.ok("--port", port)
        self.assertEqual(self.stub_log("systemctl")[-1], f"--user start {both}")
        self.assertNotIn("changed since the last run", p.stdout)
        self.change_stub("mem0ri4n")
        p = self.ok("--port", port)
        self.assertEqual(self.stub_log("systemctl")[-1], f"--user restart {both}")
        self.assertIn("binary changed since the last run: mem0ri4n", p.stdout)
        self.ok("--port", port)
        self.assertEqual(self.stub_log("systemctl")[-1], f"--user start {both}")
        self.change_stub("llama-server")
        p = self.ok("--port", port)
        self.assertEqual(self.stub_log("systemctl")[-1], f"--user restart {both}")
        self.assertIn("binary changed since the last run: llama-server", p.stdout)

    def test_a_replaced_binary_reloads_the_macos_agents(self):
        port = self.serve()
        mac = {"FAKE_UNAME": "Darwin", "FAKE_LOADED": "0"}
        self.ok("--port", port, **mac)
        n = len(self.stub_log("launchctl"))
        p = self.ok("--port", port, **mac)
        new = self.stub_log("launchctl")[n:]
        self.assertFalse([c for c in new if c.startswith(("bootout", "bootstrap"))], new)
        self.assertIn("io.github.mem0ri4n.server is loaded and unchanged", p.stdout)
        # A loaded agent whose plist did not change restarts in place.
        self.change_stub("mem0ri4n")
        n = len(self.stub_log("launchctl"))
        p = self.ok("--port", port, **mac)
        new = self.stub_log("launchctl")[n:]
        uid = os.getuid()
        self.assertIn(f"kickstart -k gui/{uid}/io.github.mem0ri4n.server", new)
        self.assertFalse([c for c in new if c.startswith(("bootout", "bootstrap"))], new)
        self.assertIn("binary changed since the last run: mem0ri4n", p.stdout)

    def test_a_changed_plist_waits_for_the_unload_before_bootstrap(self):
        port = self.serve()
        mac = {"FAKE_UNAME": "Darwin", "FAKE_LOADED": "0"}
        self.ok("--port", port, **mac)
        agents = os.path.join(self.home, "Library", "LaunchAgents")
        plist = os.path.join(agents, "io.github.mem0ri4n.embedder.plist")
        with open(plist, "a") as f:
            f.write("<!-- an older plist -->\n")
        self.change_stub("llama-server")
        n = len(self.stub_log("launchctl"))
        # launchd needs two more prints after bootout to drop the label.
        p = self.setup("--port", port, FAKE_UNLOAD_POLLS="2", **mac)
        self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
        new = self.stub_log("launchctl")[n:]
        uid = os.getuid()
        label = "io.github.mem0ri4n.embedder"
        embedder = [c for c in new if c.endswith((label, label + ".plist"))]
        self.assertEqual(embedder, [
            f"print gui/{uid}/{label}",
            f"bootout gui/{uid}/{label}",
            f"print gui/{uid}/{label}",
            f"print gui/{uid}/{label}",
            f"print gui/{uid}/{label}",
            f"bootstrap gui/{uid} {plist}",
        ])
        # The server plist did not change: it restarts in place.
        self.assertIn(f"kickstart -k gui/{uid}/io.github.mem0ri4n.server", new)

    def test_a_failed_restart_keeps_the_record_so_a_rerun_restarts_again(self):
        port = self.serve()
        both = "mem0ri4n-embedder.service mem0ri4n.service"
        state = os.path.join(self.home, ".config", "mem0ri4n", "services.state")
        self.ok("--port", port)
        before = self.read(state)
        self.change_stub("mem0ri4n")
        p = self.setup("--port", port, FAKE_RESTART_FAIL="1")
        self.assertEqual(p.returncode, 1, p.stdout + p.stderr)
        self.assertEqual(self.read(state), before)
        p = self.ok("--port", port)
        self.assertEqual(self.stub_log("systemctl")[-1], f"--user restart {both}")
        self.assertIn("binary changed since the last run: mem0ri4n", p.stdout)
        self.assertNotEqual(self.read(state), before)

    def test_a_failed_macos_restart_keeps_the_record_so_a_rerun_restarts_again(self):
        port = self.serve()
        mac = {"FAKE_UNAME": "Darwin", "FAKE_LOADED": "0"}
        state = os.path.join(self.home, ".config", "mem0ri4n", "services.state")
        self.ok("--port", port, **mac)
        before = self.read(state)
        self.change_stub("mem0ri4n")
        p = self.setup("--port", port, FAKE_KICKSTART_FAIL="1", **mac)
        self.assertEqual(p.returncode, 1, p.stdout + p.stderr)
        self.assertIn("io.github.mem0ri4n", p.stderr)
        self.assertEqual(self.read(state), before)
        n = len(self.stub_log("launchctl"))
        p = self.ok("--port", port, **mac)
        new = self.stub_log("launchctl")[n:]
        self.assertIn(f"kickstart -k gui/{os.getuid()}/io.github.mem0ri4n.server", new)
        self.assertNotEqual(self.read(state), before)

    def test_the_real_connect_binary_reads_the_file(self):
        real = os.path.join(TARGET_DIR, "debug", "mem0ri4n-connect")
        if not os.access(real, os.X_OK):
            self.skipTest(f"no {real}: run cargo test first")
        os.remove(os.path.join(self.bindir, "mem0ri4n-connect"))
        os.symlink(real, os.path.join(self.bindir, "mem0ri4n-connect"))
        p = self.ok("--no-services", "--harness", "codex")
        self.assertIn("mode: personal", p.stdout)
        self.assertIn("personal: http://127.0.0.1:3000/mcp (key set, from file), used", p.stdout)

    def test_missing_binaries_say_how_to_install(self):
        os.remove(os.path.join(self.bindir, "llama-server"))
        p = self.setup("--no-services")
        self.assertEqual(p.returncode, 1)
        self.assertIn("llama.cpp/releases", p.stderr)
        self.assertIn("brew install llama.cpp", p.stderr)
        self.assertFalse(os.path.exists(self.env_file))
        os.remove(os.path.join(self.bindir, "mem0ri4n"))
        p = self.setup("--no-services")
        self.assertEqual(p.returncode, 1)
        self.assertIn("mem0ri4n not found", p.stderr)
        self.assertIn("install.sh --embedder", p.stderr)

    def test_a_server_that_never_answers_fails_the_run(self):
        p = self.setup("--port", "1")
        self.assertEqual(p.returncode, 1)
        self.assertIn("no answer from http://127.0.0.1:1/health after 3s", p.stderr)

    def test_a_refused_key_fails_the_run(self):
        # The stub server holds another key's hash than the one setup writes.
        other = os.path.join(self.tmp, "other.env")
        with open(other, "w") as f:
            f.write("MEM0RI4N_KEYS='" + "1" * 64 + ":w=me'\n")
        self.server = FakeServer(other)
        p = self.setup("--port", str(self.server.port), "--harness", "codex")
        self.assertEqual(p.returncode, 1)
        self.assertIn("HTTP 401", p.stderr)
        connect = os.path.join(self.home, ".config", "mem0ri4n", "codex.env")
        self.assertFalse(os.path.exists(connect))

    def test_migrating_an_existing_install_keeps_its_db_key_and_port(self):
        old = os.path.join(self.tmp, "old-install")
        os.makedirs(old)
        db = os.path.join(old, "mem0ri4n.db")
        with open(db, "wb") as f:
            f.write(b"existing database bytes")
        key_file = os.path.join(old, "key")
        with open(key_file, "w") as f:
            f.write("my-old-key_1234\n")
        before = os.stat(db)
        p = self.ok("--no-services", "--port", "3001", "--db", db, "--key-file", key_file,
                    "--harness", "codex", "--scope", "work")
        text = self.read(self.env_file)
        self.assertIn(f"MEM0RI4N_DB_PATH='{db}'\n", text)
        self.assertIn("MEM0RI4N_PORT='3001'\n", text)
        self.assertIn(f"MEM0RI4N_KEYS='{sha256_text('my-old-key_1234')}:w=work'\n", text)
        self.assertNotIn("my-old-key_1234", p.stdout + p.stderr)
        after = os.stat(db)
        self.assertEqual((after.st_ino, after.st_size, after.st_mtime_ns),
                         (before.st_ino, before.st_size, before.st_mtime_ns))
        self.assertEqual(sorted(os.listdir(old)), ["key", "mem0ri4n.db"])
        self.assertFalse(os.path.exists(os.path.join(self.home, ".local", "share", "mem0ri4n",
                                                     "mem0ri4n.db")))
        connect = self.read(os.path.join(self.home, ".config", "mem0ri4n", "codex.env"))
        self.assertIn("MEM0RI4N_URL=http://127.0.0.1:3001/mcp\n"
                      "MEM0RI4N_KEY=my-old-key_1234\n", connect)
        # A plain rerun keeps the adopted key, database and port.
        p = self.ok("--no-services")
        self.assertIn("reusing the key", p.stdout)
        self.assertIn("port: keeping 3001", p.stdout)
        self.assertIn("scope: keeping work", p.stdout)
        self.assertIn(f"database: keeping {db}", p.stdout)
        self.assertIn("unchanged: " + self.env_file, p.stdout)
        self.assertFalse(os.path.exists(os.path.join(self.home, ".local", "share", "mem0ri4n",
                                                     "mem0ri4n.db")))
        # A missing --db file is refused, never created.
        missing = os.path.join(old, "nope.db")
        p = self.setup("--no-services", "--db", missing)
        self.assertEqual(p.returncode, 1)
        self.assertIn("existing database file", p.stderr)
        self.assertFalse(os.path.exists(missing))
        # A key with a quote or a space is refused, not written.
        with open(key_file, "w") as f:
            f.write('bad"key\n')
        p = self.setup("--no-services", "--key-file", key_file)
        self.assertEqual(p.returncode, 1)
        self.assertNotIn('bad"key', p.stdout + p.stderr)

    def test_other_key_entries_are_kept_and_only_the_own_entry_changes(self):
        self.ok("--no-services")
        old_hash = sha256_text(self.local_key())
        extras = ";" + "a" * 64 + ":r=team;" + "B" * 64 + ":w=ci:r=me,team"
        text = self.read(self.env_file).replace(
            f"MEM0RI4N_KEYS='{old_hash}:w=me'", f"MEM0RI4N_KEYS='{old_hash}:w=me{extras}'")
        with open(self.env_file, "w") as f:
            f.write(text)
        p = self.ok("--no-services")
        self.assertIn("unchanged: " + self.env_file, p.stdout)
        self.assertIn("key map: keeping the other entry aaaaaaaa...:r=team", p.stdout)
        # A new key and scope replace the own entry only; the old one is gone.
        key_file = os.path.join(self.tmp, "key")
        with open(key_file, "w") as f:
            f.write("new-key-5678\n")
        self.ok("--no-services", "--key-file", key_file, "--scope", "work-2")
        new_hash = sha256_text("new-key-5678")
        self.assertIn(f"MEM0RI4N_KEYS='{new_hash}:w=work-2{extras}'\n", self.read(self.env_file))
        self.assertNotIn(old_hash, self.read(self.env_file))

    def test_a_rerun_keeps_settings_it_does_not_manage(self):
        self.ok("--no-services")
        added = ("# my own settings\n"
                 "MEM0RI4N_MAINTENANCE=on\n"
                 "export MEM0RI4N_CONSOLE_MAX_ROWS=50000\n"
                 "MEM0RI4N_PORT='3222'\n"
                 "OTHER_SECRET='s3cr3t-value'\n")
        with open(self.env_file, "a") as f:
            f.write(added)
        p = self.ok("--no-services")
        text = self.read(self.env_file)
        self.assertTrue(text.endswith(
            "# Kept from the earlier file: settings setup-local.sh does not manage.\n"
            "# my own settings\n"
            "MEM0RI4N_MAINTENANCE=on\n"
            "export MEM0RI4N_CONSOLE_MAX_ROWS=50000\n"
            "OTHER_SECRET='s3cr3t-value'\n"), text)
        # The managed port is not duplicated; the user's last value wins.
        self.assertEqual(re.findall(r"^MEM0RI4N_PORT=.*$", text, re.M), ["MEM0RI4N_PORT='3222'"])
        self.assertEqual(len(re.findall(r"^# mem0ri4n personal server", text, re.M)), 1)
        self.assertEqual(len(re.findall(r"^#MEM0RI4N_LOCAL_KEY=", text, re.M)), 1)
        for name in ("MEM0RI4N_MAINTENANCE", "MEM0RI4N_CONSOLE_MAX_ROWS", "OTHER_SECRET"):
            self.assertIn(f"settings: keeping {name} from", p.stdout)
        self.assertNotIn("50000", p.stdout + p.stderr)
        self.assertNotIn("s3cr3t-value", p.stdout + p.stderr)
        # A third run changes nothing; --print hides the kept values.
        p = self.ok("--no-services")
        self.assertIn("unchanged: " + self.env_file, p.stdout)
        self.assertEqual(self.read(self.env_file), text)
        p = self.ok("--print", "--no-services")
        self.assertIn("OTHER_SECRET=<kept value hidden>", p.stdout)
        self.assertNotIn("s3cr3t-value", p.stdout + p.stderr)

    def test_a_bad_scope_is_refused(self):
        for bad in ("Work", "a_b", "x" * 65):
            p = self.setup("--no-services", "--scope", bad)
            self.assertEqual(p.returncode, 1, bad)
            self.assertIn("scope must be", p.stderr)
        self.assertFalse(os.path.exists(self.env_file))

    def test_another_server_on_the_port_stops_the_run(self):
        port = self.serve()
        p = self.setup("--port", port, FAKE_INACTIVE="1")
        self.assertEqual(p.returncode, 1)
        self.assertIn(f"port {port} already answers", p.stderr)
        self.assertEqual(self.stub_log("systemctl"), [])
        self.assertFalse(os.path.exists(self.units))
        self.assertEqual(self.server.keys_seen, [])

    def test_an_external_embedder_is_kept_on_a_plain_rerun(self):
        self.ok("--no-services", "--embedder-url", "http://127.0.0.1:9999/v1")
        os.remove(os.path.join(self.bindir, "llama-server"))
        p = self.ok("--no-services")
        self.assertIn("embedder: keeping http://127.0.0.1:9999/v1", p.stdout)
        self.assertIn("unchanged: " + self.env_file, p.stdout)

    def test_uninstall_removes_the_units_only(self):
        port = self.serve()
        self.ok("--port", port)
        p = self.ok("--uninstall")
        self.assertFalse(os.path.exists(os.path.join(self.units, "mem0ri4n.service")))
        self.assertFalse(os.path.exists(os.path.join(self.units, "mem0ri4n-embedder.service")))
        self.assertTrue(os.path.exists(self.env_file))
        self.assertTrue(os.path.exists(self.model))
        self.assertIn("--user disable --now mem0ri4n.service mem0ri4n-embedder.service",
                      self.stub_log("systemctl"))
        self.assertIn("kept:", p.stdout)


if __name__ == "__main__":
    unittest.main()
