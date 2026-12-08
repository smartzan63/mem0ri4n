"""Behaviour of deploy/embedder/run-embedder.sh, fetch-model.sh and the
embedder step of install.sh, with a fake llama-server that records its
arguments and small local files in place of the real model.

Run: python3 deploy/embedder/test_run_embedder.py
"""
import hashlib
import os
import platform
import re
import shutil
import stat
import subprocess
import tarfile
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
RUNNER = os.path.join(HERE, "run-embedder.sh")
FETCH = os.path.join(HERE, "fetch-model.sh")
INSTALL = os.path.join(ROOT, "install.sh")

FAKE_SERVER = r'''#!/bin/sh
printf '%s\n' "$@" > "$FAKE_ARGS"
'''


def script(path, text):
    with open(path, "w") as f:
        f.write(text)
    os.chmod(path, os.stat(path).st_mode | stat.S_IXUSR)


def sha256(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


def cpu_count():
    return subprocess.run(
        ["sh", "-c", "nproc 2>/dev/null || sysctl -n hw.ncpu"],
        capture_output=True, text=True, check=True,
    ).stdout.strip()


class RunnerTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="mem0ri4n-embedder-")
        self.bindir = os.path.join(self.tmp, "bin")
        os.makedirs(self.bindir)
        script(os.path.join(self.bindir, "llama-server"), FAKE_SERVER)
        self.args = os.path.join(self.tmp, "args")
        self.model = os.path.join(self.tmp, "model.gguf")
        with open(self.model, "wb") as f:
            f.write(b"not really a model")
        self.env = dict(
            os.environ,
            PATH=self.bindir + os.pathsep + os.environ["PATH"],
            FAKE_ARGS=self.args,
            EMBED_MODEL=self.model,
            EMBED_MODEL_SHA256=sha256(self.model),
            XDG_DATA_HOME=os.path.join(self.tmp, "data"),
        )
        for name in ("EMBED_BINARY", "EMBED_PORT", "EMBED_THREADS", "EMBED_GPU_LAYERS",
                     "EMBED_MODEL_URL", "EMBEDDING_MODEL", "EMBEDDING_DOC_PREFIX",
                     "EMBEDDING_QUERY_PREFIX"):
            self.env.pop(name, None)

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def run_sh(self, path, *args, **env):
        return subprocess.run(
            ["sh", path, *args], env=dict(self.env, **env),
            capture_output=True, text=True, timeout=30, check=False,
        )

    def started_with(self, **env):
        p = self.run_sh(RUNNER, "start", **env)
        self.assertEqual(p.returncode, 0, p.stderr)
        with open(self.args) as f:
            return f.read().splitlines()

    def test_default_start_uses_the_tuned_flags_on_the_cpu(self):
        args = self.started_with()
        self.assertEqual(args, [
            "-m", self.model, "--embedding", "--pooling", "mean", "-c", "8192",
            "-np", "4", "-b", "2048", "-ub", "2048", "-ngl", "0", "-t", cpu_count(),
            "--host", "127.0.0.1", "--port", "8080",
        ])

    def test_port_gpu_layers_threads_and_binary_are_configurable(self):
        other = os.path.join(self.tmp, "my-llama")
        script(other, FAKE_SERVER)
        args = " ".join(self.started_with(
            EMBED_PORT="18080", EMBED_GPU_LAYERS="99", EMBED_THREADS="3", EMBED_BINARY=other,
        ))
        self.assertIn("-ngl 99 -t 3 --host 127.0.0.1 --port 18080", args)

    def auto(self, os_name, arch, smi=None, **env):
        """Start with EMBED_GPU_LAYERS=auto on a faked OS and nvidia-smi;
        returns (the -ngl value, stderr)."""
        script(os.path.join(self.bindir, "uname"),
               f'#!/bin/sh\ncase "$1" in -s) echo {os_name} ;; -m) echo {arch} ;; esac\n')
        if smi is not None:
            script(os.path.join(self.bindir, "nvidia-smi"),
                   '#!/bin/sh\ncase "$*" in *compute-apps*)\n'
                   '  echo "/usr/bin/llama-server, 530 MiB"; exit 0 ;;\nesac\n'
                   + ('echo "NVML error"; exit 9\n' if smi == "fail" else f'echo "{smi}"\n'))
        p = self.run_sh(RUNNER, "start", EMBED_GPU_LAYERS="auto", GPU_SAMPLES="1", **env)
        self.assertEqual(p.returncode, 0, p.stderr)
        with open(self.args) as f:
            args = f.read().splitlines()
        return args[args.index("-ngl") + 1], p.stderr

    def test_auto_uses_metal_on_apple_silicon(self):
        ngl, err = self.auto("Darwin", "arm64")
        self.assertEqual(ngl, "99")
        self.assertIn("Apple silicon", err)

    def test_auto_uses_an_nvidia_gpu_only_with_enough_free_vram(self):
        self.assertEqual(self.auto("Linux", "x86_64", "17, 1734, 14569")[0], "99")
        ngl, err = self.auto("Linux", "x86_64", "0, 15400, 900")
        self.assertEqual(ngl, "0")
        self.assertIn("free low 900 MB (min 1024)", err)
        ngl, _ = self.auto("Linux", "x86_64", "0, 1000, 14000", GPU_MIN_FREE_MB="15000")
        self.assertEqual(ngl, "0")

    def test_auto_honours_the_optional_caps(self):
        busy = "17, 1734, 14569"
        self.assertEqual(self.auto("Linux", "x86_64", busy, GPU_MAX_UTIL="10")[0], "0")
        self.assertEqual(self.auto("Linux", "x86_64", busy, GPU_MAX_USED_MB="2048")[0], "99")
        full = "0, 3000, 13000"
        self.assertEqual(self.auto("Linux", "x86_64", full, GPU_MAX_USED_MB="2048")[0], "0")

    def test_auto_falls_back_to_the_cpu_when_nvidia_smi_fails_or_is_unreadable(self):
        for smi in ("fail", "[N/A], 1000, 14000", "5, 1000", ""):
            ngl, err = self.auto("Linux", "x86_64", smi)
            self.assertEqual(ngl, "0", f"{smi!r}: {err}")
            self.assertIn("-> cpu", err)

    def test_gpu_layers_stay_fixed_unless_auto(self):
        self.auto("Linux", "x86_64", "0, 1000, 14000")
        self.assertIn("-ngl\n0\n", "\n".join(self.started_with()) + "\n")
        self.assertIn("-ngl 99", " ".join(self.started_with(EMBED_GPU_LAYERS="99")))

    def test_gpu_prints_the_verdict_and_exits_by_it(self):
        self.auto("Linux", "x86_64", "4, 1734, 14166")
        p = self.run_sh(RUNNER, "gpu", GPU_SAMPLES="1")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertTrue(p.stdout.strip().endswith("-> gpu"), p.stdout)
        self.assertIn("compute apps [llama-server=530 MiB]", p.stdout)
        p = self.run_sh(RUNNER, "gpu", GPU_SAMPLES="1", GPU_MIN_FREE_MB="20000")
        self.assertEqual(p.returncode, 1)
        self.assertTrue(p.stdout.strip().endswith("-> cpu"), p.stdout)

    def test_missing_llama_server_says_where_to_get_it(self):
        p = self.run_sh(RUNNER, "start", EMBED_BINARY=os.path.join(self.tmp, "nope"))
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("llama.cpp/releases", p.stderr)
        self.assertIn("brew install llama.cpp", p.stderr)
        self.assertFalse(os.path.exists(self.args))

    def test_missing_model_says_how_to_fetch_it(self):
        p = self.run_sh(RUNNER, "start", EMBED_MODEL=os.path.join(self.tmp, "none.gguf"))
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("fetch", p.stderr)
        self.assertFalse(os.path.exists(self.args))

    def test_a_model_with_another_hash_is_refused(self):
        p = self.run_sh(RUNNER, "start", EMBED_MODEL_SHA256="0" * 64)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("sha256 mismatch", p.stderr)
        self.assertFalse(os.path.exists(self.args))
        # An own model without a pinned hash runs.
        self.assertTrue(self.started_with(EMBED_MODEL_SHA256=""))

    def test_env_prints_the_default_label_and_prefixes(self):
        p = self.run_sh(RUNNER, "env", EMBED_PORT="18080")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(p.stdout.splitlines(), [
            "EMBEDDING_PROVIDER=openai-compatible",
            "OPENAI_BASE_URL=http://127.0.0.1:18080/v1",
            "EMBEDDING_MODEL=nomic-embed-text",
            "EMBEDDING_DOC_PREFIX='search_document: '",
            "EMBEDDING_QUERY_PREFIX='search_query: '",
        ])
        p = self.run_sh(RUNNER, "env", EMBEDDING_MODEL="other", EMBEDDING_DOC_PREFIX="")
        self.assertIn("EMBEDDING_MODEL=other", p.stdout)
        self.assertIn("EMBEDDING_DOC_PREFIX=''", p.stdout)

    def test_fetch_keeps_only_a_matching_download(self):
        dest = os.path.join(self.tmp, "data", "embed", "m.gguf")
        url = "file://" + self.model
        p = self.run_sh(RUNNER, "fetch", EMBED_MODEL=dest, EMBED_MODEL_URL=url)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual(sha256(dest), sha256(self.model))
        # Present and matching: nothing to do.
        p = self.run_sh(RUNNER, "fetch", EMBED_MODEL=dest, EMBED_MODEL_URL=url)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("already present", p.stdout)
        other = os.path.join(self.tmp, "other.gguf")
        p = self.run_sh(FETCH, url, "0" * 64, other)
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("sha256 mismatch", p.stderr)
        self.assertFalse(os.path.exists(other))
        self.assertFalse(os.path.exists(other + ".part"))

    def test_the_pin_is_the_verified_upstream_file(self):
        with open(os.path.join(HERE, "model.env")) as f:
            pin = f.read()
        self.assertIn(
            "3e24342164b3d94991ba9692fdc0dd08e3fd7362e0aacc396a9a5c54a544c3b7", pin)
        self.assertRegex(pin, r"nomic-embed-text-v1\.5-GGUF/resolve/[0-9a-f]{40}/"
                              r"nomic-embed-text-v1\.5\.Q8_0\.gguf")

    def test_index_client_uses_the_same_llama_flags(self):
        with open(RUNNER) as f:
            runner = re.search(r'LLAMA_FLAGS="([^"]+)"', f.read()).group(1)
        with open(os.path.join(HERE, "index-client.sh")) as f:
            client = re.search(r"flags=\(([^)]*?) -ngl", f.read()).group(1)
        self.assertEqual(runner, client)


class InstallTest(unittest.TestCase):
    """install.sh from a file:// mirror holding a fake release."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="mem0ri4n-install-")
        machine = {"x86_64": "x86_64", "aarch64": "aarch64", "arm64": "aarch64"}[platform.machine()]
        target = ("aarch64-apple-darwin" if platform.system() == "Darwin"
                  else f"{machine}-unknown-linux-musl")
        self.mirror = os.path.join(self.tmp, "mirror")
        os.makedirs(self.mirror)
        self.asset = os.path.join(self.mirror, f"mem0ri4n-{target}.tar.gz")
        self.model = os.path.join(self.tmp, "model.gguf")
        with open(self.model, "wb") as f:
            f.write(b"tiny model")
        self.home = os.path.join(self.tmp, "home")
        self.bindir = os.path.join(self.tmp, "fakebin")
        os.makedirs(self.bindir)
        self.env = dict(
            os.environ,
            HOME=self.home,
            XDG_DATA_HOME=os.path.join(self.home, "data"),
            MEM0RI4N_RELEASE_BASE_URL="file://" + self.mirror,
            EMBED_MODEL_URL="file://" + self.model,
            EMBED_MODEL_SHA256=sha256(self.model),
        )
        self.env.pop("EMBED_MODEL", None)
        self.env.pop("EMBED_BINARY", None)

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def release(self, with_kit, with_index_client=True):
        stage = os.path.join(self.tmp, "stage")
        os.makedirs(stage, exist_ok=True)
        with tarfile.open(self.asset, "w:gz") as tar:
            for name in ("mem0ri4n", "mem0ri4n-recall", "mem0ri4n-connect"):
                path = os.path.join(stage, name)
                script(path, "#!/bin/sh\n")
                tar.add(path, arcname=name)
            tar.add(os.path.join(ROOT, "LICENSE.md"), arcname="LICENSE.md")
            if with_kit:
                names = ["model.env", "fetch-model.sh", "run-embedder.sh"]
                if with_index_client:
                    names += ["index-client.sh", "index-client.env.example"]
                for name in names:
                    tar.add(os.path.join(HERE, name), arcname=f"embedder/{name}")
                tar.add(os.path.join(ROOT, "deploy", "setup-local.sh"), arcname="setup-local.sh")
        with open(os.path.join(self.mirror, "SHA256SUMS"), "w") as f:
            f.write(f"{sha256(self.asset)}  {os.path.basename(self.asset)}\n")

    def install(self, *args):
        return subprocess.run(
            ["sh", INSTALL, *args, os.path.join(self.home, "bin")], env=self.env,
            stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=60, check=False,
        )

    def kit(self, *parts):
        return os.path.join(self.home, "data", "mem0ri4n", *parts)

    def test_embedder_flag_fetches_the_pinned_model_and_prints_the_settings(self):
        self.release(with_kit=True)
        p = self.install("--embedder")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertTrue(os.access(self.kit("embedder", "run-embedder.sh"), os.X_OK))
        self.assertEqual(stat.S_IMODE(os.stat(self.kit("setup-local.sh")).st_mode), 0o755)
        client = self.kit("embedder", "index-client.sh")
        self.assertEqual(stat.S_IMODE(os.stat(client).st_mode), 0o755)
        self.assertEqual(stat.S_IMODE(os.stat(
            self.kit("embedder", "index-client.env.example")).st_mode), 0o644)
        self.assertIn(f"Installed the index client in {client}", p.stdout)
        with open(self.kit("LICENSE.md")) as f:
            self.assertIn("MIT License", f.read())
        model = self.kit("embed", "nomic-embed-text-v1.5.Q8_0.gguf")
        self.assertEqual(sha256(model), sha256(self.model))
        self.assertIn("run-embedder.sh start", p.stdout)
        self.assertIn("EMBEDDING_MODEL=nomic-embed-text", p.stdout)

    def test_without_a_terminal_the_model_is_skipped(self):
        self.release(with_kit=True)
        p = self.install()
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("Skipped the model", p.stdout)
        self.assertFalse(os.path.exists(self.kit("embed")))

    def test_no_embedder_prints_no_local_runner_settings(self):
        self.release(with_kit=True)
        p = self.install("--no-embedder")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertTrue(os.path.exists(self.kit("embedder", "run-embedder.sh")))
        self.assertNotIn("run-embedder.sh start", p.stdout)
        self.assertNotIn("127.0.0.1", p.stdout)
        self.assertFalse(os.path.exists(self.kit("embed")))

    def test_an_older_release_without_the_kit_still_installs(self):
        self.release(with_kit=False)
        p = self.install("--embedder")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertTrue(os.path.exists(os.path.join(self.home, "bin", "mem0ri4n")))
        self.assertIn("no embedder kit", p.stdout)
        self.assertFalse(os.path.exists(self.kit("setup-local.sh")))

    def test_a_kit_without_the_index_client_still_installs_the_kit(self):
        self.release(with_kit=True, with_index_client=False)
        p = self.install("--no-embedder")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertTrue(os.path.exists(self.kit("embedder", "run-embedder.sh")))
        self.assertTrue(os.path.exists(self.kit("setup-local.sh")))
        self.assertFalse(os.path.exists(self.kit("embedder", "index-client.sh")))
        self.assertNotIn("index client", p.stdout)

    def test_a_failed_download_keeps_the_binaries(self):
        self.release(with_kit=True)
        self.env["EMBED_MODEL_SHA256"] = "0" * 64
        p = self.install("--embedder")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertTrue(os.path.exists(os.path.join(self.home, "bin", "mem0ri4n")))
        self.assertIn("Model download failed", p.stderr)


if __name__ == "__main__":
    unittest.main()
