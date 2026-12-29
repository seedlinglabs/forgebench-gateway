import contextlib
import importlib.util
import io
import json
import os
import shlex
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path
from unittest import mock

from tools.migrate_litellm import MigrationError, Status, main, migrate
from tools.migrate_litellm.gateway import find_binary, load_routes

SINGLE = """
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o-mini
      api_key: os.environ/OPENAI_KEY_A
"""

POOL = SINGLE + """  - model_name: chat
    litellm_params:
      model: openai/gpt-4o-mini
      api_key: os.environ/OPENAI_KEY_B
"""

FALLBACKS = SINGLE + """router_settings:
  fallbacks:
    - chat: [backup]
"""

CANARY = "canary-7f3a9c1e5b"


def in_fresh_python(code):
    return subprocess.run(
        [sys.executable, "-c", textwrap.dedent(code)], capture_output=True, text=True, check=True,
    ).stdout


def exports(directory):
    env = {}
    for line in (directory / "gateway.env").read_text().splitlines():
        if line.startswith("export "):
            name, _, value = shlex.split(line)[1].partition("=")
            env[name] = value
    return env


def statuses(outcome):
    return {f.path: f.status for f in outcome.findings}


def table_rows(report, header):
    lines = report[report.index(header):].split("\n\n")[0].splitlines()
    names = [c.strip() for c in lines[0].strip("|").split("|")]
    return [dict(zip(names, (c.strip() for c in line.strip("|").split("|")))) for line in lines[2:]]


class ImportTest(unittest.TestCase):
    def test_import_does_not_load_yaml(self):
        self.assertEqual(in_fresh_python("""
            import sys
            import tools.migrate_litellm
            print("yaml" in sys.modules)
        """).strip(), "False")

    def test_missing_extra_names_the_install_commands(self):
        with mock.patch.dict(sys.modules, {"yaml": None}):
            with self.assertRaises(MigrationError) as caught:
                migrate(SINGLE)
        self.assertIn("tools/requirements-migrate.txt", str(caught.exception))


@unittest.skipUnless(importlib.util.find_spec("yaml"), "needs the migrate extra")
class MigrateTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.out = self.tmp / "out"

    def convert(self, config, **options):
        text = config if isinstance(config, str) else json.dumps(config)
        outcome = migrate(text, self.out, **options)
        self.assertTrue(outcome.accepted, outcome.report)
        env = exports(self.out)
        return outcome, env, json.loads(env["FORGEBENCH_GATEWAY_MODELS"])

    def assert_blocked(self, config, path):
        text = config if isinstance(config, str) else json.dumps(config)
        outcome = migrate(text, self.out)
        self.assertFalse(outcome.accepted)
        self.assertIsNone(outcome.written)
        self.assertFalse(self.out.exists())
        self.assertIs(statuses(outcome)[path], Status.REQUIRED)
        return outcome

    def cli(self, text, *args):
        source = self.tmp / "config.yaml"
        source.write_text(text)
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            try:
                code = main([str(source), *args])
            except SystemExit as exc:
                code = exc.code
        return code, stdout.getvalue() + stderr.getvalue()

    def test_single_route_loads_in_the_gateway(self):
        outcome, env, models = self.convert(SINGLE)
        self.assertEqual(outcome.aliases, ("chat",))
        self.assertEqual(models, {"chat": "openai/gpt-4o-mini"})
        self.assertEqual(set(env), {"FORGEBENCH_GATEWAY_MODELS"})
        self.assertIn("OPENAI_KEY_A", outcome.report)
        self.assertIn("forgebench-gateway keys", outcome.report)
        self.assertEqual((self.out / "MIGRATION.md").read_text(), outcome.report)
        _, routes = load_routes({**env, "FORGEBENCH_GATEWAY_TOKEN": "test-token", "OPENAI_API_KEY": "test-key"})
        self.assertEqual((routes["chat"].family, routes["chat"].model), ("openai", "gpt-4o-mini"))

    def test_preview_writes_nothing(self):
        code, output = self.cli(SINGLE)
        self.assertEqual(code, 0)
        self.assertIn("openai/gpt-4o-mini", output)
        self.assertEqual(os.listdir(self.tmp), ["config.yaml"])

    def test_compatibility_flags_are_only_comments(self):
        _, env, _ = self.convert(SINGLE)
        text = (self.out / "gateway.env").read_text()
        for flag in ("FORGEBENCH_GATEWAY_UNVERSIONED_ROUTES", "FORGEBENCH_GATEWAY_LITELLM_CORRELATION"):
            self.assertIn(f"# export {flag}=1", text)
            self.assertNotIn(flag, env)

    def test_same_model_with_two_keys_becomes_a_pool(self):
        _, env, models = self.convert(POOL + "router_settings: {routing_strategy: least-busy, cooldown_time: 30, allowed_fails: 2}\n")
        pool = models["chat"]
        self.assertEqual(pool["model"], "openai/gpt-4o-mini")
        self.assertEqual((pool["strategy"], pool["cooldown_seconds"], pool["allowed_fails"]), ("least_busy", 30, 2))
        names = [d["key_env"] for d in pool["deployments"]]
        self.assertEqual(len(set(names)), 2)
        for name in names:
            self.assertTrue(name.startswith("FORGEBENCH_DEPLOYMENT_KEY_"))
        keys = {name: f"test-key-{i}" for i, name in enumerate(names)}
        _, routes = load_routes({**env, **keys, "FORGEBENCH_GATEWAY_TOKEN": "test-token"})
        self.assertEqual(len(routes["chat"].targets), 2)

    def pool(self, strategy, **limits):
        rows = [
            {"model_name": "chat", "litellm_params": {"model": "gpt-4.1", "api_key": f"os.environ/K{i}", **limits}}
            for i in range(2)
        ]
        return {"model_list": rows, "router_settings": {"routing_strategy": strategy}}

    def test_usage_based_routing_needs_rpm(self):
        _, _, models = self.convert(self.pool("usage-based-routing-v2", rpm=60))
        self.assertEqual(models["chat"]["strategy"], "usage_based")
        self.assertEqual([d["rpm"] for d in models["chat"]["deployments"]], [60, 60])
        self.out = self.tmp / "other"
        outcome, _, models = self.convert(self.pool("usage-based-routing"))
        self.assertEqual(models["chat"]["strategy"], "simple_shuffle")
        self.assertIs(statuses(outcome)["router_settings.routing_strategy"], Status.ADVISORY)

    def test_allowed_fails_without_cooldown_is_left_out(self):
        outcome, _, models = self.convert(POOL + "router_settings: {allowed_fails: 2}\n")
        self.assertNotIn("allowed_fails", models["chat"])
        self.assertIs(statuses(outcome)["router_settings.allowed_fails"], Status.ADVISORY)

    def test_mixed_models_withdraw_the_alias(self):
        config = POOL.replace("model: openai/gpt-4o-mini\n      api_key: os.environ/OPENAI_KEY_B",
                              "model: openai/gpt-4.1\n      api_key: os.environ/OPENAI_KEY_B")
        config += "  - model_name: other\n    litellm_params: {model: openai/gpt-4.1}\n"
        outcome = self.assert_blocked(config, "model_list[0].model_name")
        self.assertEqual(outcome.aliases, ("other",))

    def test_fallbacks_block_and_are_never_encoded(self):
        self.assert_blocked(FALLBACKS, "router_settings.fallbacks")
        code, _ = self.cli(FALLBACKS, "--out", str(self.out))
        self.assertEqual(code, 1)
        code, _ = self.cli(FALLBACKS, "--out", str(self.out), "--allow-unmapped")
        self.assertEqual(code, 0)
        self.assertEqual(json.loads(exports(self.out)["FORGEBENCH_GATEWAY_MODELS"]), {"chat": "openai/gpt-4o-mini"})
        self.assertNotIn("backup", (self.out / "gateway.env").read_text())

    def test_unknown_fields_block(self):
        for where in ("router_settings", "litellm_settings", "general_settings"):
            with self.subTest(where=where):
                self.assert_blocked(SINGLE + f"{where}: {{mystery: 1}}\n", f"{where}.mystery")
        self.assert_blocked(SINGLE + "      mystery: 1\n", "model_list[0].litellm_params.mystery")
        self.assert_blocked(SINGLE + "mystery: 1\n", "mystery")

    def test_secrets_stay_out_of_every_output(self):
        config = f"""
model_list:
  - model_name: chat
    litellm_params: {{model: openai/gpt-4o-mini, api_key: {CANARY}-a}}
  - model_name: leaky
    litellm_params: {{model: openai/gpt-4.1, api_base: "https://user:{CANARY}-b@example.com/v1"}}
general_settings:
  master_key: {CANARY}-c
  database_url: postgresql://u:{CANARY}-d@db/litellm
litellm_settings:
  cache_params: {{password: {CANARY}-e}}
  mystery_token: {CANARY}-f
"""
        code, output = self.cli(config, "--out", str(self.out), "--allow-unmapped")
        self.assertEqual(code, 0, output)
        self.assertIn("Rotate", output)
        written = "".join(p.read_text() for p in self.out.iterdir())
        self.assertNotIn(CANARY, output + written)

        for text, args, expected in (
            (f"model_list: [{CANARY}\n", (), 3),
            (f"a: {CANARY}\na: {CANARY}\n", (), 3),
            (SINGLE, (f"--{CANARY}",), 2),
        ):
            code, output = self.cli(text, *args)
            self.assertEqual(code, expected)
            self.assertNotIn(CANARY, output)

    def test_budget_caps_block_and_prices_stay_blank(self):
        config = SINGLE + "      input_cost_per_token: 0.0000025\nlitellm_settings: {max_budget: 500, budget_duration: 30d}\n"
        self.assert_blocked(config, "litellm_settings.max_budget")
        outcome, env, _ = self.convert(config, allow_unmapped=True)
        self.assertEqual(set(env), {"FORGEBENCH_GATEWAY_MODELS"})
        prices = table_rows(outcome.report, "| Policy location")
        self.assertEqual(len(prices), 2)
        for row in prices:
            self.assertEqual(row["Policy location"], "`model_prices.openai.gpt-4o-mini`")
            self.assertEqual(row["Your price"], "")
        (cap,) = table_rows(outcome.report, "| Source | Applies to")
        self.assertEqual((cap["LiteLLM cap"], cap["daily"], cap["monthly"]), ("500", "", ""))
        self.assertNotIn("FORGEBENCH_GATEWAY_TOKEN", (self.out / "gateway.env").read_text())

    def test_auth_settings_and_callbacks_do_not_block(self):
        outcome, _, _ = self.convert(
            SINGLE + "general_settings: {master_key: os.environ/M, database_url: os.environ/D}\n"
            "litellm_settings: {callbacks: [langfuse]}\n"
        )
        found = statuses(outcome)
        self.assertIs(found["general_settings.master_key"], Status.HANDOFF)
        self.assertIs(found["general_settings.database_url"], Status.HANDOFF)
        self.assertIs(found["litellm_settings.callbacks"], Status.ADVISORY)
        self.assertIn("/metrics", outcome.report)

    def test_cloud_and_compatible_routes_start(self):
        rows = [
            ("bare", {"model": "gpt-4o-mini"}, {}),
            ("az", {"model": "azure/prod", "api_base": "https://east.openai.azure.com/"}, {}),
            ("foundry", {"model": "azure_ai/prod", "api_base": "https://hub.services.ai.azure.com/models"}, {}),
            ("aws", {"model": "bedrock/anthropic.claude-v2", "aws_region_name": "us-east-1",
                     "aws_access_key_id": "os.environ/AWS_ID"}, {}),
            ("gcp", {"model": "vertex_ai/gemini-2.5-flash", "vertex_project": "my-project",
                     "vertex_location": "us-central1"}, {}),
            ("nim", {"model": "nvidia_nim/z-ai/glm-5.3-flash"}, {}),
            ("own", {"model": "hosted_vllm/team/chat", "api_base": "https://llm.example.com/v1",
                     "api_key": "os.environ/OWN"}, {}),
            ("vec", {"model": "openai/team/embed", "api_base": "https://llm.example.com/v1",
                     "api_key": "os.environ/OWN"}, {"mode": "embedding"}),
        ]
        config = {
            "model_list": [{"model_name": n, "litellm_params": p, "model_info": i} for n, p, i in rows],
            "router_settings": {"timeout": 45, "model_group_alias": {"alias": "bare"}},
        }
        _, env, models = self.convert(config)
        self.assertEqual(models, {
            "bare": "openai/gpt-4o-mini", "az": "azure/prod", "foundry": "azureai/prod",
            "aws": "bedrock/anthropic.claude-v2", "gcp": "vertex/gemini-2.5-flash",
            "nim": "nvidia/z-ai/glm-5.3-flash", "own": "openai_compatible/team/chat",
            "vec": "openai_compatible_embeddings/team/embed", "alias": "openai/gpt-4o-mini",
        })
        del env["FORGEBENCH_GATEWAY_MODELS"]
        self.assertEqual(env, {
            "AZURE_OPENAI_RESOURCE": "east", "AZURE_AI_RESOURCE": "hub", "BEDROCK_REGION": "us-east-1",
            "VERTEX_PROJECT": "my-project", "VERTEX_LOCATION": "us-central1",
            "OPENAI_COMPATIBLE_HOST": "llm.example.com", "FORGEBENCH_GATEWAY_REQUEST_TIMEOUT_S": "45",
        })
        keys = ("OPENAI_API_KEY", "AZURE_API_KEY", "AZUREAI_API_KEY", "BEDROCK_API_KEY",
                "VERTEX_ACCESS_TOKEN", "NVIDIA_API_KEY", "OPENAI_COMPATIBLE_API_KEY", "FORGEBENCH_GATEWAY_TOKEN")
        load_routes({**exports(self.out), **{k: f"test-{i}" for i, k in enumerate(keys)}})
        self.assertTrue(find_binary(), "build the native gateway before this test")

    def test_unrepresentable_rows_are_withdrawn(self):
        cases = [
            {"model": "openai/gpt-4.1", "api_key": "os.environ/OPENAI_KEY_B"},
            {"model": "groq/not-a-model"},
            {"model": "ollama/llama3"},
            {"model": "openai/*"},
            {"model": "bedrock/anthropic.claude-v2"},
            {"model": "vertex_ai/gemini-2.5-flash", "vertex_project": "my-project"},
            {"model": "hosted_vllm/m", "api_base": "http://llm.example.com/v1"},
            {"model": "hosted_vllm/m", "api_base": "https://llm.example.com:8443/v1"},
            {"model": "hosted_vllm/m", "api_base": "https://10.0.0.1/v1"},
            {"model": "hosted_vllm/m", "api_base": "https://llm.example.com/api/v1"},
            {"model": "groq/llama-3.1-8b-instant", "tags": ["team-a"]},
        ]
        for params in cases:
            with self.subTest(params=params):
                config = SINGLE + f"  - model_name: second\n    litellm_params: {json.dumps(params)}\n"
                outcome = self.assert_blocked(config, "model_list[1].model_name")
                self.assertEqual(outcome.aliases, ("chat",))

    def test_named_credentials_fill_in_rows(self):
        config = """
credential_list:
  - credential_name: shared
    credential_values: {api_key: os.environ/SHARED_KEY}
    credential_info: {}
model_list:
  - model_name: chat
    litellm_params: {model: gpt-4o-mini, litellm_credential_name: shared}
"""
        outcome, _, _ = self.convert(config)
        self.assertIn("SHARED_KEY", outcome.report)

    def test_rerun_is_idempotent_and_keeps_edits(self):
        self.convert(SINGLE)
        self.convert(SINGLE)
        edited = self.out / "gateway.env"
        edited.write_text("# edited\n")
        with self.assertRaises(MigrationError):
            migrate(SINGLE, self.out)
        self.assertEqual(edited.read_text(), "# edited\n")
