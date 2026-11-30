from __future__ import annotations

import ast
import json
import os
import re
import sys
import tempfile
import tomllib
import uuid
import unittest
import warnings
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import browser_smoke_artifacts as artifacts  # noqa: E402
import browser_smoke_input_document_previews as input_previews  # noqa: E402
import browser_smoke_webui as webui  # noqa: E402


class BrowserTaskLayoutTests(unittest.TestCase):
    def test_activity_actions_and_personal_plan_use_session_tool_tabs(self):
        source = (ROOT / 'scripts/browser_smoke_webui.py').read_text(encoding='utf-8')
        calls = [(call.func.attr, call.args[0].value) for call in ast.walk(ast.parse(source))
                 if isinstance(call, ast.Call) and isinstance(call.func, ast.Attribute)
                 and call.args and isinstance(call.args[0], ast.Constant)]
        self.assertIn(('panel', '#activity-details'), calls)
        self.assertIn(('panel', '#task-panel'), calls)
        self.assertNotIn(('click', '#queue-heading'), calls)
        self.assertNotIn('.run-dock details', source)
        self.assertNotIn('#settings-team-plan-reminder-save', source)


class BrowserSshGrantsTests(unittest.TestCase):
    def test_full_wiring_requires_current_supported_schema_and_r08_contract(self):
        pair = list(webui.SSH_HUMAN_CAPABILITIES)
        current = webui.FULL_WIRING_STORAGE_SCHEMA
        self.assertEqual(pair, ['grant.remote_ssh', 'ssh.connections.list'])
        self.assertEqual(
            webui.full_wiring_storage_contract(
                {'schema_version': current, 'capabilities': ['session.create', *pair]}),
            (current, tuple(pair)))
        for invalid in [
            {'schema_version': version, 'capabilities': pair}
            for version in (None, True, str(current), current - 7, current - 6,
                            current - 1, current + 1, current * 10)
        ] + [
            {'schema_version': current, 'capabilities': caps}
            for caps in ([], pair[:1], pair[1:], [*pair, pair[0]], [*pair, pair[1]], ['ssh.sources'], None, [1, *pair])
        ]:
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                webui.full_wiring_storage_contract(invalid)
        with self.assertRaisesRegex(ValueError, f'actual {current + 1}, expected {current}'):
            webui.full_wiring_storage_contract(
                {'schema_version': current + 1, 'capabilities': pair})

    def test_full_wiring_schema_constant_matches_current_core(self):
        storage = (ROOT / 'src/storage.rs').read_text(encoding='utf-8')
        match = re.search(r'pub const DATABASE_SCHEMA_VERSION: u32 = (\d+);', storage)
        self.assertIsNotNone(match)
        self.assertEqual(int(match.group(1)), webui.FULL_WIRING_STORAGE_SCHEMA)

    def test_full_wiring_literals_track_one_supported_schema(self):
        source = (ROOT / 'scripts/browser_smoke_webui.py').read_text(encoding='utf-8')
        for exact in [
            'FULL_WIRING_STORAGE_SCHEMA =',
            'full_wiring_schema, ssh_human_caps = full_wiring_storage_contract(full_wiring_info)',
            'document attachment storage schema is the supported Core schema',
            'result.schema_version===%d',
            'expected_full_wiring.update(ssh_human_caps)',
            'expected_full_wiring.update(full_wiring_ssh_optional_capabilities())',
            'actual.length===uniqueActual.length && uniqueActual.length===expected.length',
            'ssh_schema == FULL_WIRING_STORAGE_SCHEMA and ssh_caps == SSH_HUMAN_CAPABILITIES',
        ]:
            self.assertIn(exact, source)
        self.assertNotIn('expected_count', source)
        for stale in ('document attachment storage schema is 26', 'result.schema_version===26',
                      'R08 document attachment storage schema is 27', 'result.schema_version===27',
                      'if full_wiring_schema == 26:', 'ssh_schema == 27', 'expected26 or27'):
            self.assertNotIn(stale, source)
        self.assertNotIn('schema_version>=26', source)
        self.assertNotIn('schema_version>=27', source)

    def test_full_wiring_capabilities_are_deduplicated_and_aligned_with_core(self):
        baseline = webui.FULL_WIRING_BASELINE_CAPABILITIES
        additional = webui.FULL_WIRING_ADDITIONAL_CAPABILITIES
        ssh_human = webui.SSH_HUMAN_CAPABILITIES
        ssh_optional = tuple(cap for cap, _ in webui.SSH_OPTIONAL_CAPABILITIES)
        self.assertEqual(len(baseline), len(set(baseline)))
        self.assertEqual(len(additional), len(set(additional)))
        self.assertFalse(set(baseline) & set(additional))
        self.assertFalse((set(baseline) | set(additional)) & set(ssh_human))
        self.assertFalse((set(baseline) | set(additional) | set(ssh_human)) & set(ssh_optional))

        fixed = set(baseline) | set(additional) | set(ssh_human)
        for required in (
            'approval.inspect', 'approval.window',
            'grant.session_history.session_lifetime',
            'kb.model_global.implicit_read',
            'session.document_grant',
            'session.goal.create', 'session.goal.get', 'session.goal.update',
            'session.progress.history',
            'session.settings.live', 'session.state.window',
            'session.thinking.set', 'session.title.set',
            'session.transcript.preview', 'session.transcript.window',
            'team.member.observe', 'team.mode.set',
        ):
            self.assertIn(required, fixed)

        source = (ROOT / 'scripts/browser_smoke_webui.py').read_text(encoding='utf-8')
        self.assertNotIn('cap in full_wiring_caps', source)
        self.assertEqual(webui.full_wiring_ssh_optional_capabilities(env={}), set())
        self.assertEqual(
            webui.full_wiring_ssh_optional_capabilities(
                env={'PA_SMOKE_EXPECT_SSH_EXEC': '0', 'PA_SMOKE_EXPECT_SSH_WRITE': '0'}),
            set(),
        )
        self.assertEqual(
            webui.full_wiring_ssh_optional_capabilities(env={'PA_SMOKE_EXPECT_SSH_EXEC': '1'}),
            {'ssh.exec'},
        )
        self.assertEqual(
            webui.full_wiring_ssh_optional_capabilities(env={'PA_SMOKE_EXPECT_SSH_WRITE': '1'}),
            {'ssh.write'},
        )
        self.assertEqual(
            webui.full_wiring_ssh_optional_capabilities(
                env={'PA_SMOKE_EXPECT_SSH_EXEC': '1', 'PA_SMOKE_EXPECT_SSH_WRITE': '1'}),
            {'ssh.exec', 'ssh.write'},
        )

        core = (ROOT / 'src/core.rs').read_text(encoding='utf-8')
        block = core.split('"system.info" => {', 1)[1].split('result["capabilities"] = json!(capabilities);', 1)[0]
        module_files = {
            'team_observation': [ROOT / 'src/storage/team_observation.rs'],
            'attachment_grants': [ROOT / 'src/core/attachment_grants.rs'],
            'crate::team': [ROOT / 'src/team.rs'],
            'crate::runtime::goal_management': [ROOT / 'src/runtime/goal_management.rs'],
            'crate::runtime': [ROOT / 'src/runtime.rs', *sorted((ROOT / 'src/runtime').glob('*.rs'))],
            'crate::kb': [ROOT / 'src/kb.rs', *sorted((ROOT / 'src/kb').glob('*.rs'))],
            'pdf_preview': [ROOT / 'src/pdf_preview.rs'],
            'image_uploads': [ROOT / 'src/image_uploads.rs'],
            'document_uploads': [ROOT / 'src/document_uploads.rs'],
        }

        def resolve_rust_capability_expr(expr: str) -> list[str]:
            item = expr.strip()
            literal = re.fullmatch(r'"([^"]+)"', item)
            if literal:
                return [literal.group(1)]
            self.assertIn('::', item, f'unsupported capability expression in system.info: {item}')
            mod, name = item.rsplit('::', 1)
            self.assertIn(mod, module_files, f'unmapped Rust capability module: {mod}')
            files = module_files[mod]
            alias = re.search(
                rf'pub(?:\([^)]*\))?\s+use\s+([\w:]+)::(\w+)\s+as\s+{re.escape(name)}\s*;',
                files[0].read_text(encoding='utf-8'),
            )
            if alias:
                submod, target = alias.group(1), alias.group(2)
                files = [files[0].with_suffix('') / (submod.replace('::', '/') + '.rs')]
                name = target
            for path in files:
                text = path.read_text(encoding='utf-8')
                single = re.search(
                    rf'pub(?:\([^)]*\))?\s+const\s+{re.escape(name)}\s*:\s*&str\s*=\s*"([^"]+)"\s*;',
                    text,
                )
                if single:
                    return [single.group(1)]
                array = re.search(
                    rf'pub(?:\([^)]*\))?\s+const\s+{re.escape(name)}\s*:\s*'
                    rf'(?:&\[\s*&str\s*\]|\[\s*&str\s*;\s*\d+\s*\])\s*=\s*&?\[(.*?)\]\s*;',
                    text,
                    re.S,
                )
                if array:
                    values = re.findall(r'"([^"]+)"', array.group(1))
                    self.assertTrue(values, f'empty capability array constant: {item}')
                    return values
            self.fail(f'could not resolve Rust capability constant: {item}')

        core_capabilities = set()
        parsed_ops = 0
        for match in re.finditer(
            r'let mut capabilities = vec!\[(.*?)\];'
            r'|capabilities\.extend\(\[(.*?)\]\);'
            r'|capabilities\.extend\(([^;\[]+?)\);'
            r'|capabilities\.push\(([^;]+?)\);',
            block,
            re.S,
        ):
            if match.group(1) is not None or match.group(2) is not None:
                if match.group(2) is not None:
                    parsed_ops += 1
                body = match.group(1) if match.group(1) is not None else match.group(2)
                for raw in body.split(','):
                    cleaned = re.sub(r'//.*', '', raw).strip()
                    if cleaned:
                        core_capabilities.update(resolve_rust_capability_expr(cleaned))
            elif match.group(3) is not None:
                parsed_ops += 1
                core_capabilities.update(resolve_rust_capability_expr(match.group(3)))
            elif match.group(4) is not None:
                parsed_ops += 1
                core_capabilities.update(resolve_rust_capability_expr(match.group(4)))

        raw_ops = len(re.findall(r'capabilities\.(?:push|extend)\(', block))
        self.assertEqual(parsed_ops, raw_ops, 'every capabilities.push/extend in system.info must be parsed')
        conditional = (
            set(ssh_optional)
            | {
                'session.artifact.preview', 'session.artifact.preview.cancel',
                'session.artifact.office_preview', 'session.input.documents.preview',
            }
            | {
                'session.input.image_uploads',
                *('session.image_upload.' + method for method in ('begin', 'chunk', 'finish', 'status', 'cancel', 'list')),
            }
            | {
                'session.input.documents.page',
                'session.input.document_uploads',
                *('session.document_upload.' + method for method in ('begin', 'chunk', 'finish', 'status', 'cancel', 'list')),
            }
        )
        self.assertTrue(core_capabilities)
        self.assertFalse(fixed & conditional)
        self.assertEqual(core_capabilities, fixed | conditional)

    def test_ssh_fixture_is_public_metadata_and_no_run_sentinel(self):
        import base64
        import hashlib
        import tomllib
        with tempfile.TemporaryDirectory(dir=ROOT / "tmp") as temp:
            config = Path(temp) / 'config.toml'
            config.write_text('', encoding='utf-8')
            fingerprint = webui.install_ssh_grants_fixture(temp, config)
            value = tomllib.loads(config.read_text(encoding='utf-8'))['ssh']
            connection = value['connections']['smoke_reader']
            blob = base64.b64decode(connection['host_key_base64'])
            self.assertEqual(fingerprint, 'SHA256:' + base64.b64encode(hashlib.sha256(blob).digest()).decode().rstrip('='))
            self.assertEqual(connection['authorization_scope'], 'account_readonly')
            self.assertEqual(connection['host'], 'ssh.invalid')
            self.assertTrue(Path(value['ssh_program']).is_absolute())
            self.assertFalse(Path(connection['identity_file']).exists())
            self.assertFalse((Path(temp) / 'unexpected-ssh-launch').exists())

    def test_ssh_browser_contract_only_explicit_grant_and_revoke(self):
        import threading
        checks, clicks, snapshots, panels = [], [], [], []
        ui = SimpleNamespace(
            driver=SimpleNamespace(set_window_rect=lambda **kw: None, navigate=lambda _: None),
            type=lambda *a: None, click=clicks.append, panel=panels.append,
            js=lambda *a: {'schema_version': webui.FULL_WIRING_STORAGE_SCHEMA,
                          'capabilities': list(webui.SSH_HUMAN_CAPABILITIES)},
            check=lambda *a: checks.append(a),
            snapshot=lambda *a, **kw: snapshots.append((a, kw)))
        fixture = SimpleNamespace(lock=threading.Lock(), count=0, probes=0)
        report = {}
        with tempfile.TemporaryDirectory(dir=ROOT / "tmp") as temp, patch.object(webui, 'observe'):
            webui.exercise_ssh_grants(ui, 'http://loopback', 'token', None, None, None,
                                     temp, fixture, Path(temp), report)
        self.assertEqual(panels, ['#authorization-panel'])
        self.assertEqual(clicks.count('[data-ssh-grant]'), 1)
        self.assertEqual(clicks.count('[data-ssh-revoke]'), 1)
        self.assertEqual([a[1] for a, kw in snapshots], ['ssh-grant-narrow', 'ssh-revoke-narrow'])
        self.assertTrue(all(a[2:4] == (450, 900) and kw['preserve_scroll'] for a, kw in snapshots))
        self.assertEqual(report['ssh_grants']['model_requests'], 0)
        self.assertEqual(report['ssh_grants']['ssh_launches'], 0)
        scripts = '\n'.join(script for label, script in checks)
        for required in ['expected_configuration_sha256', 'params.confirm===true', 'host_key_sha256',
                         'elementFromPoint', '该远端账号全部可读路径', 'session.submit', 'ssh.read']:
            self.assertIn(required, scripts)


class BrowserSkillsFixtureTests(unittest.TestCase):
    def test_root_image_grant_browser_contract_keeps_explicit_scopes_and_narrow_evidence(self) -> None:
        observations = {"checks": [], "clicks": [], "snapshots": [], "viewports": []}
        image = str(uuid.UUID(int=19))
        document = str(uuid.UUID(int=20))

        def check(label, script):
            observations["checks"].append((label, script))
            if label == "root image grant is explicit and does not grant document parsing":
                return image
            if label == "root image and document permissions coexist as independent grants":
                return document
            return True

        ui = SimpleNamespace(
            check=check,
            click=lambda selector: observations["clicks"].append(selector),
            js=lambda *args: {"innerWidth": 450, "innerHeight": 814, "outerHeight": 900},
            snapshot=lambda *args, **kwargs: observations["snapshots"].append((args, kwargs)),
            driver=SimpleNamespace(
                set_window_rect=lambda **kwargs: observations["viewports"].append(kwargs)
            ),
        )
        png = b'\x89PNG\r\n\x1a\n' + bytes(4) + b'IHDR' + (450).to_bytes(4, 'big') + (814).to_bytes(4, 'big')
        with patch.object(Path, "read_bytes", return_value=png):
            result = webui.exercise_root_image_grant(
                ui, Path("unused-screenshot-fixture"), str(uuid.UUID(int=4)), Path("/attached")
            )
        self.assertEqual((result["window_width"], result["window_height"]), (450, 900))
        for filename in ("root-image-grant-narrow.png", "root-image-grant-revoke-narrow.png"):
            self.assertEqual(result["screenshot_geometry"][filename], {
                "innerWidth": 450, "innerHeight": 814, "outerHeight": 900,
                "png_width": 450, "png_height": 814,
            })
        labels = [label for label, _ in observations["checks"]]
        self.assertIn("root image grant controls remain reachable after screenshot", labels)
        self.assertIn("root image revoke remains reachable after screenshot", labels)
        self.assertEqual(result["version"], 4)
        self.assertEqual(result["explicit_revocations"], 2)
        self.assertEqual(
            [(args[1:4], kwargs) for args, kwargs in observations["snapshots"]],
            [
                (("root-image-grant-narrow", 450, 900), {"preserve_scroll": True}),
                (("root-image-grant-revoke-narrow", 450, 900), {"preserve_scroll": True}),
            ],
        )
        for target in (image, document):
            self.assertIn(
                '#root-grant-list [data-root-grant=' + json.dumps(target) + ']',
                observations["clicks"],
            )
        scripts = "\n".join(script for _, script in observations["checks"])
        for required in (
            "list?.version===4", "image_read===false", "row.document_read===false",
            "request.params.image_read===true", "!Object.hasOwn(request.params,'document_read')",
            "request.params.document_read===true", "!Object.hasOwn(request.params,'image_read')",
            "document.elementFromPoint", "parent.clientHeight", "outerHeight===900",
            "elements.push(elements[0]?.closest('li'))",
        ):
            self.assertIn(required, scripts)
        self.assertEqual(observations["viewports"][0], {"width": 450, "height": 900})
        self.assertEqual(observations["viewports"][-1], {"width": 1440, "height": 1000})

    def test_install_skills_fixture_uses_only_temporary_roots(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            roots = webui.install_skills_fixture(directory)
            self.assertEqual(roots["project"], Path(directory) / "workspace/.agents/skills")
            self.assertEqual(roots["user"], Path(directory) / "home/.agents/skills")
            self.assertEqual(roots["extra"], Path(directory) / "extra-skills")
            for source, body in (
                ("project", webui.SKILLS_PROJECT_BODY_V1),
                ("user", webui.SKILLS_USER_BODY),
                ("extra", webui.SKILLS_EXTRA_BODY),
            ):
                manifest = (roots[source] / "demo/SKILL.md").read_text(encoding="utf-8")
                self.assertIn("name: demo", manifest)
                self.assertIn(body, manifest)
            self.assertTrue((roots["extra"] / "hidden/SKILL.md").is_file())
            self.assertTrue((roots["project"] / "demo/references/example.md").is_file())

    def test_append_skills_config_is_bounded_and_source_qualified(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "core.toml"
            path.write_text("[runtime]\nmax_turn_seconds = 60\n", encoding="utf-8")
            roots = webui.install_skills_fixture(directory)
            webui.append_skills_config(path, roots)
            text = path.read_text(encoding="utf-8")
            self.assertEqual(tomllib.loads(text)["runtime"]["max_turn_seconds"], 60)
            self.assertIn("[runtime.skills]", text)
            self.assertIn('disabled = ["extra.team:hidden"]', text)
            self.assertIn("[runtime.skills.extra_dirs]", text)
            self.assertIn('team = "' + str(roots["extra"]) + '"', text)

    def test_focused_firefox_path_covers_live_selection_clear_and_frozen_snapshot(self) -> None:
        source = (ROOT / "scripts" / "browser_smoke_webui.py").read_text(encoding="utf-8")
        for needle in (
            "PA_SMOKE_SKILLS",
            "def install_skills_fixture",
            "def append_skills_config",
            "def exercise_skills",
            "type_skill('/skill project:demo')",
            "api.rpc('session.skills', scope)",
            "api.rpc('session.state', scope)['skills']",
            "/skill demo",
            "/skill project:demo",
            "/skill clear",
            "last_main_request_snapshot",
            "PROJECT-BODY-V1",
            "skills snapshot must be unavailable before a main request",
            "Core live metadata should change without changing frozen snapshot",
            "#settings-skills-disabled",
            "#settings-skills-diagnostic-scope",
            "skills panel only reads the catalog and never selects or executes",
            "!rpc.some(x=>x.method==='session.skills.read')",
        ):
            self.assertIn(needle, source)
        self.assertNotIn("tmp/deepseek.test-api-key.txt", source)

    def test_default_smoke_stays_unchanged_unless_opted_in(self) -> None:
        source = (ROOT / "scripts" / "browser_smoke_webui.py").read_text(encoding="utf-8")
        self.assertIn("if skills_fixture_enabled():", source)
        self.assertIn("else:\n            exercise_ui", source)
        self.assertIn("if skills_fixture_enabled() and '--config' in argv:", source)

    def test_webui_configuration_diagnostics_and_capability_contract(self) -> None:
        source = (ROOT / "scripts" / "browser_smoke_webui.py").read_text(encoding="utf-8")
        for needle in (
            "session.state.configuration",
            "#model-config-source",
            "#model-capabilities",
            "prompt_source",
            "prompt_bytes",
            "unavailable_reason",
            "context_window",
            "default_thinking_level",
            "settings_valid",
        ):
            self.assertIn(needle, source)
        self.assertIn("state_call['result']['configuration']", source)
        self.assertIn("configuration.capabilities missing", source)

    def test_debug_ui_asset_rendering_test_migrated_to_webui(self) -> None:
        source = (ROOT / "scripts" / "test_ui_rendering.js").read_text(encoding="utf-8")
        self.assertIn("plugins/webui/static/renderers/safe.mjs", source)
        self.assertIn("plugins/webui/static/state.mjs", source)
        self.assertIn("safe.highlight", source)
        self.assertIn("state.submission", source)
        self.assertNotIn("plugins/debug-ui", source)

    def test_shared_browser_fixture_no_longer_installs_a_debug_ui_driver(self) -> None:
        source = (ROOT / "scripts" / "browser_smoke.py").read_text(encoding="utf-8")
        self.assertIn("exercise = None", source)
        self.assertIn("no browser smoke exercise driver installed", source)
        self.assertNotIn("def exercise(driver", source)
        self.assertNotIn("debug-ui", source)



class BrowserOfficeArtifactFixtureTests(unittest.TestCase):
    def test_office_artifacts_add_exact_copies_only_in_opt_in_mode(self) -> None:
        fixture = SimpleNamespace(artifact_expected={
            fmt: {"sha256": str(index) * 64, "bytes": index}
            for index, fmt in enumerate(artifacts.FORMATS, 1)
        })
        body = {"tools": [
            {"function": {"name": name}}
            for name in ("document_inspect", "document_write", "file_read", "command_execute")
        ]}
        for enabled, count in (("0", 8), ("1", 10)):
            with self.subTest(enabled=enabled), patch.dict(os.environ, {
                "PA_SMOKE_ARTIFACTS": "1",
                "PA_SMOKE_EXPECT_OFFICE_PREVIEW": "1",
                "PA_OFFICE_PREVIEW_HOME": "/trusted/converter-fixture",
                "PA_SMOKE_OFFICE_PREVIEW": enabled,
            }):
                _, reply, finish = artifacts.artifact_reply(fixture, 1, body)
                calls = {
                    call["id"]: json.loads(call["function"]["arguments"])
                    for call in reply["tool_calls"]
                }
                self.assertEqual(finish, "tool_calls")
                self.assertEqual(len(calls), count)
                self.assertEqual(calls["artifact-generated-pdf"]["expected_sha256"],
                                 fixture.artifact_expected["pdf"]["sha256"])
                if enabled == "1":
                    for fmt in ("docx", "xlsx", "pptx"):
                        request = calls["artifact-generated-" + fmt]
                        self.assertEqual(request["source"], "sample." + fmt)
                        self.assertEqual(request["expected_sha256"], fixture.artifact_expected[fmt]["sha256"])
                        self.assertEqual(request["operations"], [artifacts.OFFICE_OPERATIONS[fmt]])
                else:
                    self.assertNotIn("source", calls["artifact-generated-docx"])
                    self.assertNotIn("artifact-generated-xlsx", calls)
                    self.assertNotIn("artifact-generated-pptx", calls)


class BrowserInputDocumentPreviewFixtureTests(unittest.TestCase):
    def test_input_preview_capability_accepts_only_closed_negotiated_formats(self):
        method = input_previews.PREVIEW
        for office, formats in ((False, ["pdf"]), (True, ["pdf", "docx", "xlsx", "pptx"])):
            with self.subTest(office=office):
                caps = {"capabilities": [method], "input_document_preview": {"version": 1, "formats": formats}}
                self.assertTrue(input_previews.preview_capability(caps, True, office))
                self.assertFalse(input_previews.preview_capability(caps, True, not office))
                self.assertFalse(input_previews.preview_capability(caps, False, office))
                for extra in ({"format": formats[0]}, {"version": True}, {"formats": list(reversed(formats)) + ["pdf"]}):
                    self.assertFalse(input_previews.preview_capability(
                        {**caps, "input_document_preview": {**caps["input_document_preview"], **extra}}, True, office,
                    ))
        self.assertTrue(input_previews.preview_capability({"capabilities": []}, False, False))
        self.assertFalse(input_previews.preview_capability(
            {"capabilities": [], "input_document_preview": None}, False, False,
        ))

    def test_input_preview_reply_is_bound_to_accepted_document_and_png_geometry(self):
        session, document, preview = (str(uuid.uuid4()) for _ in range(3))
        item = {"document_id": document, "asset": {"sha256": "a" * 64, "bytes": 17}}
        params = {"session_id": session, "document_id": document, "preview_id": preview,
                  "expected_sha256": item["asset"]["sha256"], "page": 1}
        reply = {"session_id": session, "document_id": document, "preview_id": preview,
                 "source_sha256": item["asset"]["sha256"], "page": 1, "pages": 2,
                 "width": 600, "height": 800, "bytes": 200, "sha256": "b" * 64, "mime": "image/png"}
        self.assertTrue(input_previews.closed_preview_metadata(params, reply, session, item, 1))
        for change in ({"document_id": str(uuid.uuid4())}, {"source_sha256": "c" * 64},
                       {"page": True}, {"width": 1600, "height": 1600}, {"event_id": str(uuid.uuid4())}):
            self.assertFalse(input_previews.closed_preview_metadata(params, {**reply, **change}, session, item, 1))
        self.assertFalse(input_previews.closed_preview_metadata(
            {**params, "format": "pdf"}, reply, session, item, 1,
        ))

    def test_preview_mode_is_independent_and_only_consumption_has_a_model_reply(self):
        fixture = SimpleNamespace(input_preview_documents=[
            {"document_id": str(uuid.uuid4()), "format": fmt, "asset": {"sha256": "a" * 64}}
            for fmt in input_previews.FORMATS
        ])
        content = "\n".join([
            *(f"- document_id={row['document_id']} format={row['format']}" for row in fixture.input_preview_documents),
            input_previews.PROMPT,
        ])
        body = {"messages": [{"role": "user", "content": content}]}
        self.assertEqual(input_previews.input_document_preview_reply(fixture, 1, body), (
            1, {"role": "assistant", "content": input_previews.FINAL}, "stop",
        ))
        with self.assertRaises(input_previews.base.Failure):
            input_previews.input_document_preview_reply(fixture, 2, body)
        with self.assertRaises(input_previews.base.Failure):
            input_previews.input_document_preview_reply(fixture, 1, {
                "messages": [{"role": "user", "content": "a" * 64 + "\n" + content}],
            })
        runner = (ROOT / "scripts" / "browser_smoke.py").read_text(encoding="utf-8")
        dispatch = (ROOT / "scripts" / "browser_smoke_webui.py").read_text(encoding="utf-8")
        self.assertIn("input document previews require their own fixture scenario", runner)
        self.assertIn("elif os.environ.get('PA_SMOKE_INPUT_DOCUMENT_PREVIEWS') == '1':", dispatch)
        self.assertIn("PA_SMOKE_EXPECT_INPUT_DOCUMENT_PREVIEWS", dispatch)


class BrowserQuestionsFixtureTests(unittest.TestCase):
    def test_questions_firefox_path_is_opt_in_and_covers_real_boundaries(self) -> None:
        source = (ROOT / "scripts" / "browser_smoke_webui.py").read_text(encoding="utf-8")
        fixture = (ROOT / "scripts" / "browser_smoke.py").read_text(encoding="utf-8")
        for needle in (
            "PA_SMOKE_QUESTIONS",
            "def questions_fixture_enabled",
            "elif questions_fixture_enabled():",
            "def exercise_questions",
            "b.click();b.click()",
            "if(!card)return false;",
            "ui.driver.navigate(ui.js('return location.href;'))",
            '![""" + json.dumps(multi_id) + """,""" + json.dumps(custom_id) + """].includes',
            "refresh restores session and stable answered question",
            "refreshed custom answer is actionable",
            "timeout becomes needs_input and stop question arrives",
            "immediate stop closes question and disables late answer",
            "question card at measured narrow viewport has no horizontal overflow",
            "narrow_actual_px",
            "actual.length===uniqueActual.length && uniqueActual.length===expected.length",
            "full_wiring_ssh_optional_capabilities()",
            "PA_SMOKE_EXPECT_DOCUMENT_UPLOADS",
            "document attachment storage schema is the supported Core schema",
            "office_preview_rpc = 'session.artifact.office_preview'",
            "PA_SMOKE_EXPECT_OFFICE_PREVIEW",
            "PA_SMOKE_EXPECT_IMAGE_UPLOADS",
            "'begin', 'chunk', 'finish', 'status', 'cancel', 'list'",
            "PA_SMOKE_EXPECT_PDF_PREVIEW",
            "'session.artifact.preview', 'session.artifact.preview.cancel'",
            "follow_bottom=False",
        ):
            self.assertIn(needle, source)
        self.assertIn("context_budget_tokens = 131072", fixture)
        self.assertIn('if os.environ.get("PA_SMOKE_QUESTIONS") == "1":', fixture)
        self.assertIn("def reply_questions", fixture)
        self.assertIn("return self.reply_questions(n, body, results)", fixture)
        self.assertIn('and os.environ.get("PA_SMOKE_QUESTIONS") != "1"):', fixture)
        self.assertIn("unexpected additional questions fixture request", fixture)

    def test_question_smoke_python_sources_parse(self) -> None:
        for name in ("browser_smoke.py", "browser_smoke_webui.py", "test_browser_smoke_webui.py"):
            path = ROOT / "scripts" / name
            source = path.read_text(encoding="utf-8")
            with warnings.catch_warnings():
                warnings.simplefilter("error", SyntaxWarning)
                ast.parse(source, filename=str(path))
                compile(source, str(path), "exec")

    def test_questions_opt_in_does_not_replace_default_smoke(self) -> None:
        source = (ROOT / "scripts" / "browser_smoke_webui.py").read_text(encoding="utf-8")
        self.assertIn("else:\n            exercise_ui", source)
        self.assertIn("if skills_fixture_enabled():", source)
        self.assertIn("elif jobs_fixture_enabled():", source)
        self.assertIn("elif questions_fixture_enabled():", source)
        self.assertNotIn("PA_SMOKE_QUESTIONS = '1'", source)


if __name__ == "__main__":
    unittest.main()
