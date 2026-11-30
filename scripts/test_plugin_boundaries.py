"""Preset ownership contract: local dependencies may share only the wire schema."""
from pathlib import Path
import re
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[1]
PROTOCOL = ROOT / 'crates/plugin-protocol'


class PluginBoundaryTests(unittest.TestCase):
    def test_rust_presets_own_their_implementation_dependencies(self):
        manifests = sorted((ROOT / 'plugins').glob('*/Cargo.toml'))
        self.assertTrue(manifests)
        for manifest in manifests:
            data = tomllib.loads(manifest.read_text())
            self.assertIn('package', data)
            tables = [data, *data.get('target', {}).values()]
            for table in tables:
                for kind in ('dependencies', 'dev-dependencies', 'build-dependencies'):
                    for name, dependency in table.get(kind, {}).items():
                        if not isinstance(dependency, dict):
                            continue
                        self.assertFalse(dependency.get('workspace'), (manifest, name))
                        if 'path' in dependency:
                            self.assertEqual((manifest.parent / dependency['path']).resolve(), PROTOCOL, (manifest, name))

    def test_rust_plugin_source_includes_stay_inside_the_plugin(self):
        include = re.compile(r'(?:\binclude(?:_str|_bytes)?!\s*\(\s*|\bpath\s*=\s*)"([^"]+)"')
        for plugin in (ROOT / 'plugins').iterdir():
            if not (plugin / 'Cargo.toml').exists():
                continue
            for source in plugin.rglob('*.rs'):
                for relative in include.findall(source.read_text()):
                    self.assertTrue((source.parent / relative).resolve().is_relative_to(plugin), (source, relative))

    def test_protocol_has_no_local_implementation_dependencies(self):
        data = tomllib.loads((PROTOCOL / 'Cargo.toml').read_text())
        for dependency in data.get('dependencies', {}).values():
            if isinstance(dependency, dict):
                self.assertNotIn('path', dependency)
                self.assertNotIn('workspace', dependency)


if __name__ == '__main__':
    unittest.main()
