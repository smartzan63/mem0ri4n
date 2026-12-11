"""Behaviour of deploy/embedder/index-client.sh with a fake mem0ri4n binary
and a fake embedder (a tiny HTTP server that answers /health).

Run: python3 deploy/embedder/test_index_client.py
"""
import os
import shutil
import stat
import subprocess
import tempfile
import time
import unittest

CLIENT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "index-client.sh")

# Records every call; `--check` prints a report with the statuses in
# FAKE_STATUSES ("scope/name=status,...") and exits FAKE_CHECK_RC.
FAKE_BIN = r'''#!/usr/bin/env python3
import os, sys, json, time
args = sys.argv[1:]
with open(os.environ["FAKE_CALLS"], "a") as f:
    f.write(" ".join(args) + " trigger=" + os.environ.get("MEM0RI4N_INDEX_TRIGGER", "-") + "\n")
if "--print-key-envs" in args:
    print("MEM0RI4N_INDEX_KEY")
    sys.exit(0)
repos = []
for item in filter(None, os.environ.get("FAKE_STATUSES", "").split(",")):
    label, status = item.split("=")
    scope, name = label.split("/")
    repos.append({"scope": scope, "name": name, "status": status, "error": None,
                  "report": {"mode": status, "head": "abc"}})
if "--check" in args:
    print(json.dumps({"repos": repos, "ok": 0, "skipped": 0, "failed": 0}, indent=2))
    sys.exit(int(os.environ.get("FAKE_CHECK_RC", "0")))
time.sleep(float(os.environ.get("FAKE_RUN_SECONDS", "0")))
print(json.dumps({"repos": [{"scope": "me", "name": "a", "status": "ok"}]}, indent=2))
'''

FAKE_EMBED = r'''#!/bin/sh
while [ $# -gt 0 ]; do [ "$1" = --port ] && port=$2; shift; done
cd "$FAKE_WWW" && exec python3 -m http.server --bind 127.0.0.1 "$port"
'''


def put(path, text):
    with open(path, "w") as f:
        f.write(text)


def read(path):
    with open(path) as f:
        return f.read()


def script(path, text):
    with open(path, "w") as f:
        f.write(text)
    os.chmod(path, os.stat(path).st_mode | stat.S_IXUSR)


class ClientTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="mem0ri4n-client-")
        www = os.path.join(self.tmp, "www")
        os.makedirs(www)
        put(os.path.join(www, "health"), "ok")
        script(os.path.join(self.tmp, "mem0ri4n"), FAKE_BIN)
        script(os.path.join(self.tmp, "embed"), FAKE_EMBED)
        self.calls = os.path.join(self.tmp, "calls")
        env_file = os.path.join(self.tmp, "client.env")
        with open(env_file, "w") as f:
            f.write(
                "MEM0RI4N_INDEX_CLIENT=always\n"
                f"INDEX_REPOS_CONFIG={self.tmp}/repos.json\n"
                "EMBED_MODEL=/dev/null\n"
                "INDEX_SERVER_URL=http://127.0.0.1:9\n"
                "EMBEDDING_MODEL=test-model\n"
                "MEM0RI4N_INDEX_KEY=test-key\n"
                f"EMBED_BINARY={self.tmp}/embed\n"
                f"MEM0RI4N_BIN={self.tmp}/mem0ri4n\n"
                "EMBED_HEALTH_TIMEOUT=20\n"
            )
        self.env = dict(
            os.environ,
            MEM0RI4N_INDEX_CLIENT_ENV=env_file,
            XDG_STATE_HOME=os.path.join(self.tmp, "state"),
            FAKE_CALLS=self.calls,
            FAKE_WWW=www,
        )
        self.env.pop("MEM0RI4N_INDEX_TRIGGER", None)
        self.env.pop("MEM0RI4N_INDEX_CLIENT_LOCKED", None)

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def run_client(self, *args, **env):
        return subprocess.run(
            ["bash", CLIENT, *args], env=dict(self.env, **env),
            capture_output=True, text=True, timeout=60, check=False,
        )

    def call_lines(self):
        return read(self.calls).splitlines() if os.path.exists(self.calls) else []

    def runs(self):
        return [c for c in self.call_lines() if "--check" not in c and "--print-key-envs" not in c]

    def last(self, p):
        return p.stdout.strip().splitlines()[-1]

    def test_nothing_to_do_skips_the_embedder(self):
        p = self.run_client(FAKE_CHECK_RC="4", FAKE_STATUSES="me/a=current")
        self.assertEqual(self.last(p), "index-client: skipped current exit=0", p.stderr)
        self.assertEqual(self.runs(), [])

    def test_blocked_or_failed_skips_the_embedder(self):
        p = self.run_client(FAKE_CHECK_RC="5", FAKE_STATUSES="me/a=failed")
        self.assertEqual(self.last(p), "index-client: skipped blocked exit=0", p.stderr)
        self.assertEqual(self.runs(), [])

    def test_only_the_stale_entries_run(self):
        p = self.run_client(
            FAKE_CHECK_RC="0", FAKE_STATUSES="me/a=current,team/b=stale,me/c=stale"
        )
        self.assertEqual(self.last(p), "index-client: ran ok exit=0", p.stderr)
        [run] = self.runs()
        self.assertIn("--only team/b --only me/c", run)
        self.assertNotIn("--only me/a", run)

    def test_catching_up_entries_run_like_stale_ones(self):
        p = self.run_client(
            FAKE_CHECK_RC="0", FAKE_STATUSES="me/a=current,me/b=catching-up"
        )
        self.assertEqual(self.last(p), "index-client: ran ok exit=0", p.stderr)
        [run] = self.runs()
        self.assertIn("--only me/b", run)
        self.assertNotIn("--only me/a", run)

    def test_an_older_binary_exit_runs_every_entry(self):
        p = self.run_client(FAKE_CHECK_RC="1", FAKE_STATUSES="")
        self.assertEqual(self.last(p), "index-client: ran ok exit=0", p.stderr)
        [run] = self.runs()
        self.assertNotIn("--only", run)

    def test_trigger_reaches_every_index_repos_call(self):
        self.run_client("--trigger", "idle", FAKE_CHECK_RC="4")
        lines = self.call_lines()
        self.assertTrue(lines)
        self.assertTrue(all(line.endswith("trigger=idle") for line in lines), lines)
        p = self.run_client("--trigger", "hourly")
        self.assertEqual(p.returncode, 2)

    def test_a_second_trigger_during_a_run_is_queued_and_run_after(self):
        env = dict(FAKE_CHECK_RC="0", FAKE_STATUSES="me/a=stale", FAKE_RUN_SECONDS="2")
        first = subprocess.Popen(
            ["bash", CLIENT], env=dict(self.env, **env),
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        deadline = time.time() + 20
        while time.time() < deadline and not self.runs():
            time.sleep(0.05)
        second = self.run_client(**env)
        self.assertEqual(self.last(second), "index-client: skipped queued exit=0")
        _, err = first.communicate(timeout=60)
        self.assertEqual(first.returncode, 0, err)
        self.assertEqual(len(self.runs()), 2, "the holder ran once more for the queued trigger")
        self.assertIn("running again", err)
        # The lock is free afterwards.
        p = self.run_client(FAKE_CHECK_RC="4")
        self.assertEqual(self.last(p), "index-client: skipped current exit=0")

    def test_mkdir_lock_is_used_where_flock_is_missing(self):
        # A PATH without flock (the macOS default).
        bindir = os.path.join(self.tmp, "bin")
        os.makedirs(bindir)
        for tool in ("bash", "env", "mktemp", "rm", "rmdir", "mkdir", "cat", "awk",
                     "curl", "seq", "kill", "sleep", "tee", "grep", "python3", "head", "sh"):
            path = shutil.which(tool)
            if path:
                os.symlink(path, os.path.join(bindir, tool))
        lockdir = os.path.join(self.tmp, "state", "mem0ri4n", "index-client.lock.d")
        os.makedirs(lockdir)
        # A live holder: queued.
        holder = subprocess.Popen(["sleep", "30"])
        try:
            put(os.path.join(lockdir, "pid"), str(holder.pid))
            p = self.run_client(PATH=bindir, FAKE_CHECK_RC="4")
            self.assertEqual(self.last(p), "index-client: skipped queued exit=0", p.stderr)
        finally:
            holder.kill()
            holder.wait()
        # A dead holder: taken over, and released after the run.
        p = self.run_client(PATH=bindir, FAKE_CHECK_RC="4")
        self.assertEqual(self.last(p), "index-client: skipped current exit=0", p.stderr)
        self.assertFalse(os.path.exists(lockdir))


if __name__ == "__main__":
    unittest.main()
