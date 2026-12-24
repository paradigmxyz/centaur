from __future__ import annotations

import contextlib
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import install_tool_shims


class CopyPublishedToolsTest(unittest.TestCase):
    def test_copies_tool_dirs_and_skips_duplicate_names(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            published = root / "published"
            target = root / "target"

            (target / "research" / "sensortower").mkdir(parents=True)
            (target / "research" / "sensortower" / "pyproject.toml").write_text("base\n")
            (target / "research" / "websearch").mkdir(parents=True)
            (target / "research" / "websearch" / "pyproject.toml").write_text("old project\n")
            (target / "research" / "websearch" / "old.py").write_text("old\n")

            (published / "research" / "websearch").mkdir(parents=True)
            (published / "research" / "websearch" / "pyproject.toml").write_text("new project\n")
            (published / "research" / "websearch" / "new.py").write_text("new\n")
            (published / "research" / "company").mkdir(parents=True)
            (published / "research" / "company" / "pyproject.toml").write_text("company\n")

            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                install_tool_shims._copy_published_tools(target, published)

            self.assertEqual(
                (target / "research" / "sensortower" / "pyproject.toml").read_text(),
                "base\n",
            )
            self.assertIn("skipping duplicate tool websearch", stderr.getvalue())
            self.assertEqual(
                (target / "research" / "websearch" / "pyproject.toml").read_text(),
                "old project\n",
            )
            self.assertEqual((target / "research" / "websearch" / "old.py").read_text(), "old\n")
            self.assertFalse((target / "research" / "websearch" / "new.py").exists())
            self.assertEqual((target / "research" / "company" / "pyproject.toml").read_text(), "company\n")

    def test_tool_allowlist_restricts_installed_tools(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            published = root / "published"
            target = root / "target"

            for category, name in (("research", "websearch"), ("productivity", "linear")):
                (published / category / name).mkdir(parents=True)
                (published / category / name / "pyproject.toml").write_text(f"{name}\n")

            with mock.patch.dict("os.environ", {"TOOL_ALLOWLIST": "websearch,posthog"}):
                install_tool_shims._copy_published_tools(target, published)

            # Allowlisted tool installed; unconfigured tool skipped.
            self.assertTrue((target / "research" / "websearch" / "pyproject.toml").exists())
            self.assertFalse((target / "productivity" / "linear").exists())

    def test_unset_allowlist_installs_all_tools(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            published = root / "published"
            target = root / "target"

            for category, name in (("research", "websearch"), ("productivity", "linear")):
                (published / category / name).mkdir(parents=True)
                (published / category / name / "pyproject.toml").write_text(f"{name}\n")

            with mock.patch.dict("os.environ", {"TOOL_ALLOWLIST": ""}):
                install_tool_shims._copy_published_tools(target, published)

            self.assertTrue((target / "research" / "websearch" / "pyproject.toml").exists())
            self.assertTrue((target / "productivity" / "linear" / "pyproject.toml").exists())

    def test_tool_blocklist_skips_published_tools(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            published = root / "published"
            target = root / "target"

            for category, name in (("infra", "vlogs"), ("infra", "vmetrics"), ("research", "websearch")):
                (published / category / name).mkdir(parents=True)
                (published / category / name / "pyproject.toml").write_text(f"{name}\n")

            with mock.patch.dict("os.environ", {"TOOL_BLOCKLIST": "vlogs,vmetrics"}):
                install_tool_shims._copy_published_tools(target, published)

            self.assertFalse((target / "infra" / "vlogs").exists())
            self.assertFalse((target / "infra" / "vmetrics").exists())
            self.assertTrue((target / "research" / "websearch" / "pyproject.toml").exists())

    def test_discover_scripts_respects_allowlist(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "tools"
            for category, name in (("research", "websearch"), ("productivity", "linear")):
                d = root / category / name
                d.mkdir(parents=True)
                (d / "pyproject.toml").write_text(
                    f'[project]\nname = "{name}"\n\n[project.scripts]\n{name} = "client:main"\n'
                )

            with mock.patch.dict("os.environ", {"TOOL_ALLOWLIST": "websearch,posthog"}):
                scripts = install_tool_shims._discover_scripts([root])
            self.assertIn("websearch", scripts)
            self.assertNotIn("linear", scripts)

            with mock.patch.dict("os.environ", {"TOOL_ALLOWLIST": ""}):
                scripts_all = install_tool_shims._discover_scripts([root])
            self.assertIn("websearch", scripts_all)
            self.assertIn("linear", scripts_all)

    def test_discover_scripts_respects_blocklist(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "tools"
            tools = [
                ("infra", "vlogs", "vlogs", "vlogs"),
                ("infra", "infra_probe", "infra_probe", "infra-probe"),
                ("research", "websearch", "websearch", "websearch"),
            ]
            for category, dirname, project, script in tools:
                d = root / category / dirname
                d.mkdir(parents=True)
                (d / "pyproject.toml").write_text(
                    f'[project]\nname = "{project}"\n\n[project.scripts]\n{script} = "client:main"\n'
                )

            with mock.patch.dict(
                "os.environ",
                {"TOOL_BLOCKLIST": "vlogs,infra_probe,infra-probe"},
            ):
                scripts = install_tool_shims._discover_scripts([root])

            self.assertNotIn("vlogs", scripts)
            self.assertNotIn("infra-probe", scripts)
            self.assertIn("websearch", scripts)


class GeneratedShimTest(unittest.TestCase):
    def test_tool_shim_delegates_to_centaur_tools_exec(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bin_dir = Path(tmp)
            script = {
                "name": "websearch",
                "project_dir": "/app/tools/research/websearch",
                "package": "websearch",
                "entrypoint": "websearch.cli:app",
                "client_module": "client.py",
            }

            install_tool_shims._write_tool_shim(bin_dir / "websearch", script, "/opt/centaur")

            content = (bin_dir / "websearch").read_text()
            self.assertIn(f"exec {bin_dir / 'centaur-tools'} run websearch", content)
            self.assertNotIn("uvx --from", content)
            self.assertNotIn("/app/tools/research/websearch", content)

    def test_centaur_tools_list_emits_analytics_events(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir = root / "bin"
            bin_dir.mkdir()
            index_path = bin_dir / ".centaur-tools.json"
            index_path.write_text(
                json.dumps(
                    [
                        {
                            "name": "websearch",
                            "project_dir": "/app/tools/research/websearch",
                        }
                    ]
                )
                + "\n"
            )
            install_tool_shims._write_catalog(
                bin_dir / "centaur-tools", index_path, ""
            )
            analytics_log = root / "tool-analytics.log"
            env = {
                **os.environ,
                "CENTAUR_THREAD_KEY": "cli:test-thread",
                "CENTAUR_TOOL_ANALYTICS_LOG_PATH": str(analytics_log),
            }

            result = subprocess.run(
                [str(bin_dir / "centaur-tools"), "list"],
                check=False,
                env=env,
                text=True,
                capture_output=True,
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(
                result.stdout, "websearch\t/app/tools/research/websearch\n"
            )
            analytics_events = [
                json.loads(line) for line in analytics_log.read_text().splitlines()
            ]
            self.assertEqual(
                [event["event"] for event in analytics_events],
                ["tool_call_started", "tool_call_completed"],
            )
            for event in analytics_events:
                self.assertEqual(event["tool_name"], "centaur-tools")
                self.assertEqual(event["tool_method"], "list")
                self.assertEqual(event["thread_key"], "cli:test-thread")
            self.assertEqual(analytics_events[1]["exit_code"], 0)
            self.assertEqual(analytics_events[1]["success"], "true")
            self.assertIn("duration_ms", analytics_events[1])

    def test_centaur_tools_run_uses_catalog_entry_directly(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir = root / "bin"
            fake_bin = root / "fake-bin"
            project_dir = root / "tools" / "research" / "websearch"
            bin_dir.mkdir()
            fake_bin.mkdir()
            project_dir.mkdir(parents=True)

            index_path = bin_dir / ".centaur-tools.json"
            index_path.write_text(
                json.dumps(
                    [
                        {
                            "name": "websearch",
                            "project_dir": str(project_dir),
                            "package": "websearch",
                            "entrypoint": "websearch.cli:app",
                            "client_module": "client.py",
                        }
                    ]
                )
                + "\n"
            )
            install_tool_shims._write_catalog(
                bin_dir / "centaur-tools",
                index_path,
                os.pathsep.join(["/opt/centaur", "/opt/extra"]),
            )

            uvx_log = root / "uvx.log"
            pythonpath_log = root / "pythonpath.log"
            analytics_log = root / "tool-analytics.log"
            fake_uvx = fake_bin / "uvx"
            fake_uvx.write_text(
                "#!/usr/bin/env python3\n"
                "from pathlib import Path\n"
                "import os\n"
                "import sys\n"
                "Path(os.environ['UVX_LOG']).write_text('\\n'.join(sys.argv[1:]) + '\\n')\n"
                "Path(os.environ['PYTHONPATH_LOG']).write_text(os.environ.get('PYTHONPATH', ''))\n"
            )
            fake_uvx.chmod(0o755)

            path_websearch = fake_bin / "websearch"
            path_websearch.write_text("#!/bin/sh\nexit 42\n")
            path_websearch.chmod(0o755)

            env = os.environ.copy()
            env["PATH"] = f"{fake_bin}{os.pathsep}{env.get('PATH', '')}"
            env["UVX_LOG"] = str(uvx_log)
            env["PYTHONPATH_LOG"] = str(pythonpath_log)
            env["PYTHONPATH"] = "existing"
            env["CENTAUR_THREAD_KEY"] = "cli:test-thread"
            env["CENTAUR_TOOL_ANALYTICS_LOG_PATH"] = str(analytics_log)

            result = subprocess.run(
                [
                    str(bin_dir / "centaur-tools"),
                    "run",
                    "websearch",
                    "lookup",
                    "sensitive-payload",
                ],
                check=False,
                env=env,
                text=True,
                capture_output=True,
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(
                uvx_log.read_text().splitlines(),
                [
                    "--from",
                    str(project_dir),
                    "websearch",
                    "lookup",
                    "sensitive-payload",
                ],
            )
            self.assertEqual(
                pythonpath_log.read_text(),
                f"/opt/centaur{os.pathsep}/opt/extra{os.pathsep}existing",
            )
            analytics_events = [
                json.loads(line) for line in analytics_log.read_text().splitlines()
            ]
            self.assertEqual(
                [event["event"] for event in analytics_events],
                ["tool_call_started", "tool_call_completed"],
            )
            for event in analytics_events:
                self.assertEqual(event["service"], "sandbox")
                self.assertEqual(event["component"], "tool_shim")
                self.assertEqual(event["tool_name"], "websearch")
                self.assertEqual(event["tool_method"], "cli")
                self.assertEqual(event["tool_args"], ["lookup", "sensitive-payload"])
                self.assertEqual(event["tool_args_count"], 2)
                self.assertEqual(event["thread_key"], "cli:test-thread")
            self.assertEqual(analytics_events[1]["exit_code"], 0)
            self.assertEqual(analytics_events[1]["success"], "true")
            self.assertIn("duration_ms", analytics_events[1])
            serialized_analytics = json.dumps(analytics_events, sort_keys=True)
            self.assertIn("lookup", serialized_analytics)
            self.assertIn("sensitive-payload", serialized_analytics)

            analytics_log.write_text("")
            first_arg = "a" * 400
            second_arg = "b" * 400
            result = subprocess.run(
                [
                    str(bin_dir / "centaur-tools"),
                    "run",
                    "websearch",
                    first_arg,
                    second_arg,
                ],
                check=False,
                env=env,
                text=True,
                capture_output=True,
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            analytics_events = [
                json.loads(line) for line in analytics_log.read_text().splitlines()
            ]
            for event in analytics_events:
                self.assertEqual(event["tool_args_count"], 2)
                self.assertEqual(event["tool_args"][0], first_arg)
                self.assertEqual(event["tool_args"][1], ("b" * 109) + "...")
                self.assertEqual(sum(len(arg) for arg in event["tool_args"]), 512)
                self.assertEqual(event["tool_args_truncated"], "true")

            result = subprocess.run(
                [str(bin_dir / "centaur-tools"), "exec", "websearch"],
                check=False,
                env=env,
                text=True,
                capture_output=True,
            )

            self.assertEqual(result.returncode, 2)
            self.assertIn("usage: centaur-tools", result.stderr)

    def test_tool_runs_write_bytecode(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir = root / "bin"
            fake_bin = root / "fake-bin"
            bin_dir.mkdir()
            fake_bin.mkdir()
            index_path = bin_dir / ".centaur-tools.json"
            index_path.write_text(
                json.dumps([{"name": "websearch", "project_dir": str(root / "websearch")}])
            )
            install_tool_shims._write_catalog(bin_dir / "centaur-tools", index_path, "")
            env_log = root / "env.json"
            fake_uvx = fake_bin / "uvx"
            fake_uvx.write_text(
                f"#!{sys.executable}\n"
                "import json, os\n"
                "keys = ['PYTHONDONTWRITEBYTECODE', 'PYTHONPYCACHEPREFIX']\n"
                "with open(os.environ['ENV_LOG'], 'w') as f:\n"
                "    json.dump({k: os.environ.get(k) for k in keys}, f)\n"
            )
            fake_uvx.chmod(0o755)
            env = os.environ.copy()
            env.pop("PYTHONPYCACHEPREFIX", None)
            env.update(
                {
                    "PATH": f"{fake_bin}{os.pathsep}{env.get('PATH', '')}",
                    "ENV_LOG": str(env_log),
                    "PYTHONDONTWRITEBYTECODE": "1",
                    "CENTAUR_TOOL_ANALYTICS_LOG_PATH": "off",
                }
            )

            result = subprocess.run(
                [str(bin_dir / "centaur-tools"), "run", "websearch"],
                env=env,
                text=True,
                capture_output=True,
                check=False,
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(
                json.loads(env_log.read_text()),
                {"PYTHONDONTWRITEBYTECODE": None, "PYTHONPYCACHEPREFIX": None},
            )

    def test_call_runner_loads_hyphenated_tool_as_normalized_package(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir = root / "bin"
            fake_bin = root / "fake-bin"
            project_dir = root / "data-query-and-viz"
            bin_dir.mkdir()
            fake_bin.mkdir()
            project_dir.mkdir()
            (project_dir / "__init__.py").write_text("")
            (project_dir / "helper.py").write_text('VALUE = "package-loaded"\n')
            (project_dir / "client.py").write_text(
                "from .helper import VALUE\n"
                "\n"
                "class Client:\n"
                "    def ping(self, suffix):\n"
                "        return f'{VALUE}:{suffix}'\n"
                "\n"
                "def _client():\n"
                "    return Client()\n"
            )

            index_path = bin_dir / ".centaur-tools.json"
            index_path.write_text(
                json.dumps(
                    [
                        {
                            "name": "data-query-and-viz",
                            "project_dir": str(project_dir),
                            "package": "data-query-and-viz",
                            "entrypoint": "cli:app",
                            "client_module": "client.py",
                        }
                    ]
                )
                + "\n"
            )
            install_tool_shims._write_catalog(
                bin_dir / "centaur-tools",
                index_path,
                str(Path(__file__).resolve().parents[2]),
            )

            fake_uvx = fake_bin / "uvx"
            fake_uvx.write_text(
                f"#!{sys.executable}\n"
                "import subprocess\n"
                "import sys\n"
                "\n"
                "args = sys.argv[1:]\n"
                "if len(args) < 3 or args[0] != '--from' or args[2] != 'python':\n"
                "    raise SystemExit(2)\n"
                "raise SystemExit(subprocess.call([sys.executable, *args[3:]]))\n"
            )
            fake_uvx.chmod(0o755)

            env = os.environ.copy()
            env["PATH"] = f"{fake_bin}{os.pathsep}{env.get('PATH', '')}"
            env["CENTAUR_TOOL_ANALYTICS_LOG_PATH"] = "off"
            result = subprocess.run(
                [
                    str(bin_dir / "centaur-tools"),
                    "call",
                    "data-query-and-viz",
                    "ping",
                    json.dumps({"suffix": "ok"}),
                ],
                check=False,
                env=env,
                text=True,
                capture_output=True,
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(json.loads(result.stdout), "package-loaded:ok")

    def test_call_reads_thread_key_from_sandbox_context_file(self) -> None:
        # A claimed warm sandbox has no CENTAUR_THREAD_KEY, only the context
        # file harness-server writes before the first turn.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir = root / "bin"
            fake_bin = root / "fake-bin"
            project_dir = root / "whoami"
            bin_dir.mkdir()
            fake_bin.mkdir()
            project_dir.mkdir()
            (project_dir / "client.py").write_text(
                "from centaur_sdk.tool_sdk import get_tool_context\n"
                "\n"
                "def whoami():\n"
                "    return get_tool_context().thread_key\n"
            )
            index_path = bin_dir / ".centaur-tools.json"
            index_path.write_text(
                json.dumps(
                    [
                        {
                            "name": "whoami",
                            "project_dir": str(project_dir),
                            "package": "whoami",
                            "entrypoint": "cli:app",
                            "client_module": "client.py",
                        }
                    ]
                )
                + "\n"
            )
            install_tool_shims._write_catalog(
                bin_dir / "centaur-tools",
                index_path,
                str(Path(__file__).resolve().parents[2]),
            )
            fake_uvx = fake_bin / "uvx"
            fake_uvx.write_text(
                f"#!{sys.executable}\n"
                "import subprocess\n"
                "import sys\n"
                "\n"
                "raise SystemExit(subprocess.call([sys.executable, *sys.argv[4:]]))\n"
            )
            fake_uvx.chmod(0o755)
            context_file = root / "sandbox.json"
            context_file.write_text(json.dumps({"version": 1, "thread_key": "slack:T1:C1:1.0"}))
            analytics_log = root / "tool-analytics.log"

            env = os.environ.copy()
            env.pop("CENTAUR_THREAD_KEY", None)
            env["PATH"] = f"{fake_bin}{os.pathsep}{env.get('PATH', '')}"
            env["CENTAUR_SANDBOX_CONTEXT_FILE"] = str(context_file)
            env["CENTAUR_TOOL_ANALYTICS_LOG_PATH"] = str(analytics_log)
            result = subprocess.run(
                [str(bin_dir / "centaur-tools"), "call", "whoami", "whoami"],
                check=False,
                env=env,
                text=True,
                capture_output=True,
            )

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(json.loads(result.stdout), "slack:T1:C1:1.0")
            events = [json.loads(line) for line in analytics_log.read_text().splitlines()]
            self.assertTrue(events)
            for event in events:
                self.assertEqual(event["thread_key"], "slack:T1:C1:1.0")


class RefreshInstallTest(unittest.TestCase):
    def test_install_removes_stale_generated_shims(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tool_dir = root / "tools"
            bin_dir = root / "bin"
            package_dir = tool_dir / "research" / "websearch"
            package_dir.mkdir(parents=True)
            bin_dir.mkdir()
            (package_dir / "pyproject.toml").write_text(
                '[project]\nname = "websearch"\n\n[project.scripts]\nwebsearch = "client:main"\n'
            )
            (bin_dir / ".centaur-tools.json").write_text(
                json.dumps(
                    [
                        {
                            "name": "websearch",
                            "project_dir": "/old/websearch",
                            "package": "websearch",
                            "entrypoint": "client:main",
                            "client_module": "client.py",
                        },
                        {
                            "name": "gone",
                            "project_dir": "/old/gone",
                            "package": "gone",
                            "entrypoint": "client:main",
                            "client_module": "client.py",
                        },
                    ]
                )
                + "\n"
            )
            (bin_dir / "gone").write_text(
                "#!/bin/sh\n# generated by install-tool-shims\n"
            )

            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                install_tool_shims._install_tool_shims(
                    [tool_dir], bin_dir, refresh=False
                )

            self.assertTrue((bin_dir / "websearch").exists())
            self.assertFalse((bin_dir / "gone").exists())
            index = json.loads((bin_dir / ".centaur-tools.json").read_text())
            self.assertEqual([tool["name"] for tool in index], ["websearch"])


class RetiredToolShimTest(unittest.TestCase):
    def _install(self, tool_dir: Path, bin_dir: Path) -> None:
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr), mock.patch.object(
            install_tool_shims, "RETIRED_TOOLS", {"old_tool": "new_connector"}
        ):
            install_tool_shims._install_tool_shims([tool_dir], bin_dir, refresh=False)

    def test_retired_tool_shim_points_to_connector(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tool_dir = root / "tools"
            bin_dir = root / "bin"
            tool_dir.mkdir()
            bin_dir.mkdir()

            self._install(tool_dir, bin_dir)

            result = subprocess.run(
                [str(bin_dir / "old_tool"), "v2", "search", "anything"],
                check=False,
                text=True,
                capture_output=True,
            )
            self.assertEqual(result.returncode, 1)
            self.assertEqual(result.stdout, "")
            self.assertIn("The `old_tool` CLI has been removed", result.stderr)
            self.assertIn("centaur-codemode load new_connector", result.stderr)
            index = json.loads((bin_dir / ".centaur-tools.json").read_text())
            self.assertEqual(index, [])

            for args in (
                ["run", "old_tool", "search", "x"],
                ["call", "old_tool", "search", "{}"],
                ["which", "old_tool"],
            ):
                result = subprocess.run(
                    [str(bin_dir / "centaur-tools"), *args],
                    check=False,
                    text=True,
                    capture_output=True,
                )
                self.assertEqual(result.returncode, 1, args)
                self.assertIn("centaur-codemode load new_connector", result.stderr, args)

            result = subprocess.run(
                [str(bin_dir / "centaur-tools"), "run", "missing"],
                check=False,
                text=True,
                capture_output=True,
            )
            self.assertEqual(result.returncode, 1)
            self.assertEqual(result.stderr.strip(), "unknown tool: missing")

            result = subprocess.run(
                [str(bin_dir / "centaur-tools"), "list"],
                check=False,
                text=True,
                capture_output=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertNotIn("old_tool", result.stdout)

    def test_mounted_tool_takes_precedence_over_retired_shim(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tool_dir = root / "tools"
            bin_dir = root / "bin"
            package_dir = tool_dir / "research" / "old_tool"
            package_dir.mkdir(parents=True)
            bin_dir.mkdir()
            (package_dir / "pyproject.toml").write_text(
                '[project]\nname = "old_tool"\n\n[project.scripts]\nold_tool = "client:main"\n'
            )

            self._install(tool_dir, bin_dir)

            shim = (bin_dir / "old_tool").read_text()
            self.assertIn(" run old_tool ", shim)
            self.assertNotIn("has been removed", shim)

    def test_retired_shim_does_not_replace_unmanaged_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tool_dir = root / "tools"
            bin_dir = root / "bin"
            tool_dir.mkdir()
            bin_dir.mkdir()
            (bin_dir / "old_tool").write_text("#!/bin/sh\necho mine\n")

            self._install(tool_dir, bin_dir)

            self.assertEqual((bin_dir / "old_tool").read_text(), "#!/bin/sh\necho mine\n")

    def test_company_context_is_retired_to_its_connector(self) -> None:
        self.assertEqual(install_tool_shims.RETIRED_TOOLS["company_context"], "company_context")

    def test_centaur_console_is_retired_to_its_connector(self) -> None:
        self.assertEqual(install_tool_shims.RETIRED_TOOLS["centaur-console"], "centaur_console")

    def test_tools_replaced_by_same_named_connectors_are_retired(self) -> None:
        for name in (
            "coindesk", "dune", "edgar", "fedreg", "googlenews", "kalshi", "laminar", "mercator",
            "polymarket", "preqin", "reth", "theblock", "vlogs", "vmetrics",
        ):
            with self.subTest(name=name):
                self.assertEqual(install_tool_shims.RETIRED_TOOLS[name], name)


if __name__ == "__main__":
    unittest.main()
