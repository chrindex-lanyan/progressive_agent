"""Preset crates may use their own implementation and the shared wire schema."""
from pathlib import Path
import re
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[1]
PROTOCOL = ROOT / 'crates/plugin-protocol'


class PluginBoundaryTests(unittest.TestCase):
    def test_rust_presets_own_their_implementation_dependencies(self) -> None:
        manifests = sorted((ROOT / 'plugins').rglob('Cargo.toml'))
        self.assertTrue(manifests)
        for manifest in manifests:
            plugin = ROOT / 'plugins' / manifest.relative_to(ROOT / 'plugins').parts[0]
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
                            path = (manifest.parent / dependency['path']).resolve()
                            self.assertTrue(path == PROTOCOL or path.is_relative_to(plugin), (manifest, name))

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
