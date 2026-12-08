"""Behaviour of hooks/git/mem0ri4n-index in real scratch repos.

Run: python3 hooks/git/test_mem0ri4n_index.py
"""
import os
import shutil
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

HOOK = os.path.join(os.path.dirname(os.path.abspath(__file__)), "mem0ri4n-index")
NAMES = ("post-commit", "post-merge", "post-rewrite")


def git(cwd, *args, env=None):
    return subprocess.run(
        ["git", "-c", "user.name=t", "-c", "user.email=t@t", *args],
        cwd=cwd, env=env, check=True, capture_output=True, text=True,
    ).stdout


class HookTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="mem0ri4n-githook-")
        self.env = dict(os.environ, XDG_STATE_HOME=os.path.join(self.tmp, "state"))
        self.marker = os.path.join(self.tmp, "runs")
        git(self.tmp, "init", "-q", "--bare", "remote.git")
        for c in ("a", "b"):
            git(self.tmp, "clone", "-q", "remote.git", c)
            hooks = os.path.join(self.tmp, c, ".git", "hooks")
            for name in NAMES:
                shutil.copy(HOOK, os.path.join(hooks, name))
        self.a = os.path.join(self.tmp, "a")
        self.b = os.path.join(self.tmp, "b")

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def configure(self, repo, cmd=None):
        git(repo, "config", "mem0ri4n.indexCommand", cmd or f"echo run >> {self.marker}")

    def commit(self, repo, name, text="x"):
        with open(os.path.join(repo, name), "w") as f:
            f.write(text)
        git(repo, "add", name, env=self.env)
        git(repo, "commit", "-q", "-m", name, env=self.env)

    def runs(self, expect):
        # The command runs detached; give it a moment to land.
        deadline = time.time() + 5
        while time.time() < deadline:
            n = Path(self.marker).read_text().count("run") if os.path.exists(self.marker) else 0
            if n >= expect:
                break
            time.sleep(0.05)
        time.sleep(0.2)
        return Path(self.marker).read_text().count("run") if os.path.exists(self.marker) else 0

    def test_unconfigured_clone_does_nothing(self):
        self.commit(self.a, "one.md")
        self.assertEqual(self.runs(0), 0)
        self.assertFalse(os.path.exists(os.path.join(self.tmp, "state", "mem0ri4n")))

    def test_commit_runs_once_and_logs(self):
        self.configure(self.a)
        self.commit(self.a, "one.md")
        self.assertEqual(self.runs(1), 1)
        log = Path(self.tmp, "state", "mem0ri4n", "git-hook.log").read_text()
        self.assertIn("post-commit", log)
        self.assertIn("head=", log)

    def test_amend_runs_once(self):
        self.commit(self.a, "one.md")
        self.configure(self.a)
        with open(os.path.join(self.a, "one.md"), "w") as f:
            f.write("changed")
        git(self.a, "commit", "-q", "-a", "--amend", "-m", "one2", env=self.env)
        self.assertEqual(self.runs(1), 1)

    def test_rebase_pull_runs_once_not_per_replayed_commit(self):
        self.commit(self.a, "one.md")
        git(self.a, "push", "-q", "origin", "HEAD:main")
        git(self.b, "pull", "-q", "origin", "main", env=self.env)
        self.commit(self.b, "two.md")
        self.commit(self.b, "three.md")
        self.commit(self.a, "four.md")
        git(self.a, "push", "-q", "origin", "HEAD:main")
        self.configure(self.b)
        git(self.b, "pull", "-q", "--rebase", "origin", "main", env=self.env)
        self.assertEqual(self.runs(1), 1)

    def test_fast_forward_pull_runs(self):
        self.commit(self.a, "one.md")
        git(self.a, "push", "-q", "origin", "HEAD:main")
        git(self.b, "pull", "-q", "origin", "main", env=self.env)
        self.commit(self.a, "two.md")
        git(self.a, "push", "-q", "origin", "HEAD:main")
        self.configure(self.b)
        git(self.b, "pull", "-q", "--ff-only", "origin", "main", env=self.env)
        self.assertEqual(self.runs(1), 1)

    def test_commit_does_not_wait_for_the_command(self):
        self.configure(self.a, f"sleep 3; echo run >> {self.marker}")
        t0 = time.time()
        self.commit(self.a, "one.md")
        self.assertLess(time.time() - t0, 1.5, "the commit waited on the index run")
        self.assertEqual(self.runs(1), 1)

    def test_command_sees_no_git_repo_env_and_the_commit_trigger(self):
        out = os.path.join(self.tmp, "env")
        self.configure(
            self.a,
            f'echo "idx=${{GIT_INDEX_FILE-unset}} dir=${{GIT_DIR-unset}} '
            f'trigger=${{MEM0RI4N_INDEX_TRIGGER-unset}}" > {out}; echo run >> {self.marker}',
        )
        self.commit(self.a, "one.md")
        self.assertEqual(self.runs(1), 1)
        self.assertEqual(Path(out).read_text().strip(), "idx=unset dir=unset trigger=commit")

    def test_log_names_the_outcome_but_never_the_command(self):
        self.configure(self.a, f"true secret-token-value; echo run >> {self.marker}")
        self.commit(self.a, "one.md")
        self.assertEqual(self.runs(1), 1)
        log = Path(self.tmp, "state", "mem0ri4n", "git-hook.log").read_text()
        self.assertIn("started", log)
        self.assertNotIn("secret-token-value", log)

    def test_log_is_cut_once_it_grows_large(self):
        state = os.path.join(self.tmp, "state", "mem0ri4n")
        os.makedirs(state)
        log = os.path.join(state, "git-hook.log")
        with open(log, "w") as f:
            for i in range(5000):
                f.write(f"old line {i:05d} " + "x" * 60 + "\n")
        self.configure(self.a)
        self.commit(self.a, "one.md")
        self.assertEqual(self.runs(1), 1)
        lines = Path(log).read_text().splitlines()
        self.assertLessEqual(len(lines), 510)
        self.assertIn("old line 04999", "\n".join(lines))
        self.assertNotIn("old line 00000", "\n".join(lines))

    def test_an_empty_command_does_nothing(self):
        git(self.a, "config", "mem0ri4n.indexCommand", "")
        self.commit(self.a, "one.md")
        self.assertEqual(self.runs(0), 0)
        self.assertFalse(os.path.exists(os.path.join(self.tmp, "state", "mem0ri4n")))

    def test_an_unwritable_state_folder_never_fails_the_commit(self):
        blocker = os.path.join(self.tmp, "blocker")
        open(blocker, "w").close()
        env = dict(self.env, XDG_STATE_HOME=blocker)
        self.configure(self.a)
        with open(os.path.join(self.a, "one.md"), "w") as f:
            f.write("x")
        git(self.a, "add", "one.md", env=env)
        git(self.a, "commit", "-q", "-m", "one", env=env)
        self.assertEqual(self.runs(0), 0)
        self.assertEqual(git(self.a, "log", "--format=%s").strip(), "one")

    def test_without_setsid_the_command_runs_under_nohup(self):
        bin_dir = os.path.join(self.tmp, "bin")
        os.makedirs(bin_dir)
        for tool in ("git", "sh", "basename", "mkdir", "wc", "tail", "mv", "date", "nohup"):
            path = shutil.which(tool)
            self.assertIsNotNone(path, tool)
            os.symlink(path, os.path.join(bin_dir, tool))
        env = dict(self.env, PATH=bin_dir)
        self.configure(self.a)
        with open(os.path.join(self.a, "one.md"), "w") as f:
            f.write("x")
        git(self.a, "add", "one.md", env=env)
        git(self.a, "commit", "-q", "-m", "one", env=env)
        self.assertEqual(self.runs(1), 1)
        log = Path(self.tmp, "state", "mem0ri4n", "git-hook.log").read_text()
        self.assertIn("started (nohup)", log)


if __name__ == "__main__":
    unittest.main()
