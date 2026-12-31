#!/usr/bin/env python3
"""Isolated packaging contract tests. Never tags or commits the real repository."""
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))


class PortablePackTests(unittest.TestCase):
    def test_help_and_extra_arguments(self):
        entry = [sys.executable, str(ROOT / "scripts" / "pack_release.py")]
        with tempfile.TemporaryDirectory() as work:
            help_result = subprocess.run(
                [*entry, "--help"], cwd=work, capture_output=True, text=True, timeout=30
            )
            self.assertEqual(help_result.returncode, 0, help_result.stderr)
            self.assertIn("--debug", help_result.stdout)
            self.assertIn("--package", help_result.stdout)
            result = subprocess.run(
                [*entry, "linux", "x86_64", "extra"],
                cwd=work,
                capture_output=True,
                timeout=30,
            )
            self.assertNotEqual(result.returncode, 0)

    def test_appimage_runtime_download_validates_arch_and_is_cached_once(self):
        import pack_release
        from unittest import mock

        runtime, _ = PackTests._fake_type2_plugin_image()
        with tempfile.TemporaryDirectory() as work:
            source = Path(work) / "type2-runtime"
            source.write_bytes(runtime)
            self.assertEqual(
                pack_release._download_appimage_runtime(source.as_uri(), "x86_64"),
                runtime,
            )
            self.assertIsNone(
                pack_release._download_appimage_runtime(source.as_uri(), "aarch64")
            )
            original_urls = pack_release.APPIMAGE_RUNTIME_DOWNLOAD_URLS
            pack_release.APPIMAGE_RUNTIME_DOWNLOAD_URLS = {
                **original_urls,
                "x86_64": source.as_uri(),
            }
            try:
                with (
                    mock.patch.dict(
                        os.environ,
                        {
                            "HOME": work,
                            "USERPROFILE": work,
                            "XDG_CACHE_HOME": "",
                            "APPIMAGETOOL_RUNTIME_FILE": "",
                        },
                        clear=True,
                    ),
                    mock.patch.object(
                        pack_release,
                        "_download_appimage_runtime",
                        wraps=pack_release._download_appimage_runtime,
                    ) as download,
                ):
                    first = pack_release._prepare_appimage_runtime(
                        Path(work), Path(work) / "bundle", "x86_64"
                    )
                    self.assertEqual(download.call_count, 1)
                    self.assertEqual(
                        first,
                        Path(work) / ".cache/progressive-agent/appimage-runtime-x86_64",
                    )
                    self.assertEqual(first.read_bytes(), runtime)
                    second = pack_release._prepare_appimage_runtime(
                        Path(work), Path(work) / "bundle", "x86_64"
                    )
                    self.assertEqual(second, first)
                    self.assertEqual(download.call_count, 1)
            finally:
                pack_release.APPIMAGE_RUNTIME_DOWNLOAD_URLS = original_urls

    def test_cargo_config_declares_linux_and_windows_targets_without_hardcoded_default(self):
        import tomllib

        root_config = tomllib.loads(
            (ROOT / ".cargo/config.toml").read_text(encoding="utf-8")
        )
        self.assertNotIn(
            "target",
            root_config.get("build", {}),
            "root .cargo/config.toml must not hardcode a single-OS build.target",
        )
        targets = root_config.get("target", {})
        for expected in (
            "x86_64-unknown-linux-musl",
            "aarch64-unknown-linux-musl",
            "x86_64-unknown-linux-gnu",
            "x86_64-pc-windows-msvc",
        ):
            self.assertIn(expected, targets)
        desktop_cfg_path = ROOT / "desktop/.cargo/config.toml"
        if desktop_cfg_path.exists():
            desktop_config = tomllib.loads(desktop_cfg_path.read_text(encoding="utf-8"))
            self.assertNotIn(
                "target",
                desktop_config.get("build", {}),
                "desktop/.cargo/config.toml must not hardcode a single-OS build.target",
            )
        self.assertTrue(
            (ROOT / "desktop/src-tauri/capabilities").is_dir(),
            "Tauri build script must not watch a missing capabilities path",
        )

    def test_archive_equal_size_content_tampering_is_rejected(self):
        import pack_release

        name = "release-v1.2.3-progressive_agent"
        with tempfile.TemporaryDirectory() as work:
            archive = Path(work) / "tampered.tar.gz"
            with tarfile.open(archive, "w:gz") as tar:
                directory = tarfile.TarInfo(name)
                directory.type, directory.mode = tarfile.DIRTYPE, 0o755
                tar.addfile(directory)
                payload = tarfile.TarInfo(name + "/payload")
                payload.size, payload.mode = 4, 0o644
                tar.addfile(payload, io.BytesIO(b"evil"))
            expected = {
                "payload": pack_release.StagedFile(
                    hashlib.sha256(b"good").hexdigest(), 4, 0o644
                )
            }
            with self.assertRaisesRegex(pack_release.PackError, "SHA-256"):
                pack_release._verify_tar(archive, name, expected)


class PackTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="pack-contract-")
        self.base = Path(self.tmp.name)
        self.root = self.base / "project with spaces"
        self.root.mkdir()
        (self.root / "scripts").mkdir()
        (self.root / "desktop" / "scripts").mkdir(parents=True)
        (self.root / "desktop" / "src-tauri").mkdir(parents=True)
        for name in [
            "pack.sh",
            "scripts/pack_release.py",
            "scripts/license_inventory.py",
            "desktop/scripts/stage-runtime.sh",
            "desktop/.gitignore",
        ]:
            shutil.copy2(ROOT / name, self.root / name)
        (self.root / "Cargo.toml").write_text(
            '[package]\nname="progressive_agent"\nversion="99.88.77"\n'
        )
        (self.root / "Cargo.lock").write_text("fixture lock\n")
        (self.root / "LICENSE").write_text("fixture MIT\n")
        (self.root / "THIRD_PARTY_NOTICES.md").write_text("fixture third party\n")
        (self.root / "config").mkdir()
        (self.root / "config/example.toml").write_text("max_clients=4\n")
        (self.root / "config/default.toml").write_text("max_clients=4\n")
        self.write("config/local.toml", "TOKEN=NEVER_PACKAGE")
        self.write(".progressive-agent/secret", "NEVER_PACKAGE")
        self.write("tmp/cache/secret", "NEVER_PACKAGE")
        self.write(".env", "NEVER_PACKAGE")
        self.write(
            ".gitignore",
            "release-*/\n*.tar.gz\n*.AppImage\n*.AppImage.sha256\n"
            "target*/\nconfig/local.toml\n.progressive-agent/\ntmp/\n.env\n",
        )
        self.write(
            "plugins/browser/Cargo.toml",
            '[package]\nname="pa-browser"\nversion="99.88.77"\n',
        )
        self.write(
            "plugins/browser/plugin.json",
            '{"id":"browser","version":"99.88.77","kind":"tool","command":"pa-browser"}\n',
        )
        self.write(
            "plugins/openai-oauth/Cargo.toml",
            '[package]\nname="pa-provider-openai-oauth"\nversion="99.88.77"\n',
        )
        self.write(
            "plugins/openai-oauth/plugin.json",
            '{"id":"openai-oauth","version":"99.88.77","kind":"provider","command":"pa-provider-openai-oauth"}\n',
        )
        self.write(
            "plugins/coding-plans/Cargo.toml",
            '[package]\nname="pa-provider-coding-plans"\nversion="99.88.77"\n',
        )
        self.write(
            "plugins/coding-plans/plugin.json",
            '{"id":"coding-plans","version":"99.88.77","kind":"provider","command":"pa-provider-coding-plans"}\n',
        )
        self.write(
            "plugins/deepseek/Cargo.toml",
            '[package]\nname="pa-provider-deepseek"\nversion="99.88.77"\n',
        )
        self.write(
            "plugins/deepseek/plugin.json",
            json.dumps(
                {
                    "id": "deepseek",
                    "name": "deepseek",
                    "version": "99.88.77",
                    "kind": "provider",
                    "command": "pa-provider-deepseek",
                }
            )
            + "\n",
        )
        self.write(
            "plugins/webui/Cargo.toml",
            '[package]\nname="pa-webui"\nversion="99.88.77"\n',
        )
        self.write(
            "desktop/src-tauri/Cargo.toml",
            '[package]\nname="progressive-agent-desktop"\nversion="0.1.0"\n[workspace]\n',
        )
        self.write(
            "desktop/src-tauri/tauri.conf.json",
            json.dumps(
                {
                    "productName": "Progressive Agent",
                    "version": "0.1.0",
                    "bundle": {"targets": ["appimage"]},
                }
            )
            + "\n",
        )
        self.target = self.base / "custom cargo output"
        self.desktop_target = self.base / "custom desktop cargo output"
        self.sysroot = self.base / "fake-sysroot"
        lld_path = (
            self.sysroot / "lib/rustlib/x86_64-unknown-linux-gnu/bin/rust-lld"
        )
        lld_path.parent.mkdir(parents=True, exist_ok=True)
        lld_path.write_bytes(b"fake-rust-lld")
        lld_path.chmod(0o755)
        for triple in ("x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"):
            lib_dir = self.sysroot / "lib/rustlib" / triple / "lib"
            lib_dir.mkdir(parents=True, exist_ok=True)
            (lib_dir / "libstd.rlib").write_bytes(b"fake-std")
        self.fake = self.base / "fake-bin"
        self.fake.mkdir()
        self.write_fake(
            "cargo",
            r'''import hashlib,json,os,pathlib,sys
root=pathlib.Path(os.environ['FIXTURE_ROOT'])
target=pathlib.Path(os.environ['FIXTURE_TARGET'])
desktop_target=pathlib.Path(os.environ['FIXTURE_DESKTOP_TARGET'])
args=sys.argv[1:]
with open(os.environ['FIXTURE_CALLS'],'a') as f:
 f.write(json.dumps(args)+'\n')
if args and args[0]=='tauri':
 if os.environ.get('FAKE_NO_TAURI'):
  sys.stderr.write('error: no such command: `tauri`\n')
  raise SystemExit(101)
 if len(args)>=2 and args[1]=='--version':
  print('tauri-cli 2.5.0')
  raise SystemExit(0)
 if len(args)>=2 and args[1]=='build':
  if os.environ.get('FAKE_TAURI_BUILD_FAIL'):
   sys.stderr.write('fake tauri build failure\n')
   raise SystemExit(43)
  if os.environ.get('FAKE_DIRTY_DURING_TAURI_BUILD'):
   (root/'untracked-tauri-change').write_text('dirty during tauri build')
  cfg_path=args[args.index('--config')+1]
  cfg=json.loads(pathlib.Path(cfg_path).read_text(encoding='utf-8'))
  runtime_file=os.environ.get('APPIMAGETOOL_RUNTIME_FILE')
  runtime_info=None
  if runtime_file:
   rp=pathlib.Path(runtime_file)
   runtime_info={'path':runtime_file,'exists':rp.is_file()}
   if rp.is_file():
    data=rp.read_bytes()
    runtime_info['size']=len(data)
    runtime_info['sha256']=hashlib.sha256(data).hexdigest()
  with open(os.environ['FIXTURE_TAURI_CALLS'],'a') as f:
   f.write(json.dumps({'args':args,'cwd':os.getcwd(),'config':cfg,'runtime':runtime_info})+'\n')
  manifest_file=root/'desktop'/'runtime'/'runtime-manifest.json'
  if not manifest_file.is_file():
   sys.stderr.write('missing staged desktop runtime-manifest.json\n')
   raise SystemExit(44)
  profile='debug' if '--debug' in args else 'release'
  triple=args[args.index('--target')+1] if '--target' in args else None
  bundle_dir=(desktop_target/triple if triple else desktop_target)/profile/'bundle'/'appimage'
  bundle_dir.mkdir(parents=True,exist_ok=True)
  if os.environ.get('FAKE_TAURI_NO_OUTPUT'):
   raise SystemExit(0)
  ver=cfg.get('version','0.1.0')
  arch_tag='aarch64' if (triple and 'aarch64' in triple) else 'amd64'
  out_file=bundle_dir/f'Progressive Agent_{ver}_{arch_tag}.AppImage'
  out_file.write_bytes(f'fixture appimage {profile} {ver} {triple or "native"}'.encode())
  out_file.chmod(0o755)
  if os.environ.get('FAKE_TAURI_MULTI_OUTPUT'):
   extra=bundle_dir/f'Progressive Agent_{ver}_extra.AppImage'
   extra.write_bytes(b'extra appimage')
   extra.chmod(0o755)
  raise SystemExit(0)
 raise SystemExit(4)
if 'metadata' in args:
 if '--manifest-path' in args:
  mp=pathlib.Path(args[args.index('--manifest-path')+1]).resolve()
  if mp==(root/'desktop'/'src-tauri'/'Cargo.toml').resolve():
   print(json.dumps({
    'packages':[{'name':'progressive-agent-desktop','version':'0.1.0','id':'progressive-agent-desktop','manifest_path':str(mp),'targets':[{'name':'progressive-agent-desktop','kind':['bin']}]}],
    'workspace_members':['progressive-agent-desktop'],
    'workspace_root':str(mp.parent),
    'target_directory':str(desktop_target),
   }))
   raise SystemExit(0)
 packages=[]
 for name,manifest,binary in [('progressive_agent','Cargo.toml','progressive-agent'),('pa-webui','plugins/webui/Cargo.toml','webui'),('pa-provider-deepseek','plugins/deepseek/Cargo.toml','pa-provider-deepseek'),('pa-provider-openai-oauth','plugins/openai-oauth/Cargo.toml','pa-provider-openai-oauth'),('pa-provider-coding-plans','plugins/coding-plans/Cargo.toml','pa-provider-coding-plans'),('pa-browser','plugins/browser/Cargo.toml','pa-browser')]:
  packages.append({'name':name,'version':'99.88.77','id':name,'manifest_path':str(root/manifest),'targets':[{'name':binary,'kind':['bin']}]})
 if os.environ.get('FAKE_CORE_OWNS_PLUGIN'):
  packages[0]['targets'].append(packages[1]['targets'].pop())
 print(json.dumps({'packages':packages,'workspace_members':[p['id'] for p in packages],'workspace_root':str(root),'target_directory':str(target)}))
elif 'fetch' in args:
 pass
elif 'build' in args:
 if os.environ.get('FAKE_BUILD_FAIL'):raise SystemExit(42)
 if os.environ.get('FAKE_DIRTY_DURING_BUILD'):
  (root/'untracked-build-change').write_text('source changed during build')
 triple=args[args.index('--target')+1]
 profile='release' if '--release' in args else 'debug'
 out=target/triple/profile;out.mkdir(parents=True,exist_ok=True)
 if '-p' in args and 'pa-remote-helper' in args:
  p=out/'pa-helper';p.write_bytes(('fixture binary '+profile+' pa-helper '+triple).encode());p.chmod(0o755)
  raise SystemExit(0)
 names=['progressive-agent'] if os.environ.get('FAKE_MISSING_WEBUI') else ['progressive-agent','webui','pa-provider-deepseek','pa-provider-openai-oauth','pa-provider-coding-plans','pa-browser']
 if os.environ.get('FAKE_WITH_SSH_HELPER'):
  names.extend(['pa-workspace-ssh','pa-helper'])
 for name in names:
  payload=('fixture binary '+profile+' '+name+' '+triple) if name=='pa-helper' else ('fixture binary '+profile+' '+name)
  p=out/name;p.write_bytes(payload.encode());p.chmod(0o755)
else:raise SystemExit(3)
''',
        )
        self.write_fake(
            "rustc",
            r'''import os,pathlib,sys
args=sys.argv[1:]
if args==['--print','sysroot']:
 sr=pathlib.Path(os.environ['FIXTURE_SYSROOT'])
 if os.environ.get('FAKE_NO_RUST_LLD'):
  lld=sr/'lib'/'rustlib'/'x86_64-unknown-linux-gnu'/'bin'/'rust-lld'
  if lld.exists(): lld.unlink()
 missing=set(x for x in os.environ.get('FAKE_MISSING_HELPER_TARGETS','').split(',') if x)
 for t in missing:
  d=sr/'lib'/'rustlib'/t/'lib'
  if d.exists():
   for f in d.iterdir(): f.unlink()
 print(str(sr))
 raise SystemExit(0)
print('rustc 1.95.0 (fixture)\nhost: x86_64-unknown-linux-gnu\nrelease: 1.95.0')
''',
        )
        self.write_fake(
            "rustup",
            r'''import os,sys
missing=set(x for x in os.environ.get('FAKE_MISSING_HELPER_TARGETS','').split(',') if x)
for t in ('x86_64-unknown-linux-gnu','x86_64-unknown-linux-musl','aarch64-unknown-linux-musl'):
 if t not in missing:
  print(t)
''',
        )
        self.write_fake(
            "pkg-config",
            r'''import os,sys
args=sys.argv[1:]
if os.environ.get('FAKE_NO_PKG_CONFIG'):
 raise SystemExit(127)
if '--version' in args:
 print('0.29.2')
 raise SystemExit(0)
missing=set(x for x in os.environ.get('FAKE_MISSING_PKG_CONFIG','').split(',') if x)
if '--exists' in args:
 mod=args[-1]
 raise SystemExit(1 if mod in missing else 0)
raise SystemExit(0)
''',
        )
        self.env = {
            "PATH": str(self.fake) + os.pathsep + os.defpath,
            "HOME": str(self.base),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_TERMINAL_PROMPT": "0",
            "FIXTURE_ROOT": str(self.root),
            "FIXTURE_TARGET": str(self.target),
            "FIXTURE_DESKTOP_TARGET": str(self.desktop_target),
            "FIXTURE_SYSROOT": str(self.sysroot),
            "FIXTURE_CALLS": str(self.base / "cargo-calls.jsonl"),
            "FIXTURE_TAURI_CALLS": str(self.base / "tauri-calls.jsonl"),
        }
        fixture_runtime = self.base / "fixture-appimage-runtime"
        fixture_runtime.write_bytes(b"fixture appimage runtime")
        self.env["APPIMAGETOOL_RUNTIME_FILE"] = str(fixture_runtime)
        self.git("init", "-q")
        self.git(
            "add",
            "pack.sh",
            "scripts",
            "plugins",
            "desktop",
            "Cargo.toml",
            "Cargo.lock",
            "LICENSE",
            "THIRD_PARTY_NOTICES.md",
            "config/default.toml",
            "config/example.toml",
            ".gitignore",
        )
        self.git(
            "-c",
            "user.name=Pack Test",
            "-c",
            "user.email=pack@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=" + os.devnull,
            "commit",
            "-qm",
            "fixture",
        )

    def tearDown(self):
        self.tmp.cleanup()

    def write(self, name, text):
        p = self.root / name
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)

    def write_fake(self, name, body):
        p = self.fake / name
        p.write_text("#!" + sys.executable + "\n" + body)
        p.chmod(0o755)

    def git(self, *args):
        return subprocess.run(
            ["git", *args],
            cwd=self.root,
            env=self.env,
            check=True,
            capture_output=True,
            text=True,
        ).stdout.strip()

    @staticmethod
    def sha(p):
        return hashlib.sha256(p.read_bytes()).hexdigest()

    def run_pack(self, *args, **env):
        merged = {**self.env, **env}
        return subprocess.run(
            [sys.executable, str(self.root / "scripts/pack_release.py"), *args],
            cwd=self.base,
            env=merged,
            capture_output=True,
            text=True,
            timeout=30,
        )

    def successful(self, *args, **env):
        result = self.run_pack(*args, **env)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result

    def archives(self):
        return sorted(self.root.glob("*.tar.gz"))

    def appimages(self):
        return sorted(self.root.glob("*.AppImage"))

    def appimage_checksums(self):
        return sorted(self.root.glob("*.AppImage.sha256"))

    def calls(self):
        path = self.base / "cargo-calls.jsonl"
        return (
            []
            if not path.exists()
            else [json.loads(s) for s in path.read_text().splitlines()]
        )

    def tauri_calls(self):
        path = self.base / "tauri-calls.jsonl"
        return (
            []
            if not path.exists()
            else [json.loads(s) for s in path.read_text().splitlines()]
        )

    def release(self, name):
        return self.root / (
            "release-v1.2.3-progressive_agent" + ("-debug" if name == "debug" else "")
        )

    def rc_release(self, version="0.2.0-rc.1"):
        return self.root / ("release-v" + version + "-progressive_agent")

    def assert_checksums(self, release):
        for line in (release / "SHA256SUMS").read_text().splitlines():
            digest, name = line.split(None, 1)
            self.assertEqual(self.sha(release / name.lstrip("* ")), digest)

    def assert_appimage_checksum(self, appimage, checksum_file):
        self.assertEqual(stat.S_IMODE(appimage.stat().st_mode), 0o755)
        self.assertEqual(stat.S_IMODE(checksum_file.stat().st_mode), 0o644)
        line = checksum_file.read_text(encoding="utf-8").strip()
        digest, name = line.split("  ", 1)
        self.assertEqual(name, appimage.name)
        self.assertEqual(digest, self.sha(appimage))

    def assert_rc_archive_closed(self, release, archive):
        with tarfile.open(archive) as tar:
            members = tar.getmembers()
            actual = {info.name.rstrip("/") for info in members}
            expected = {release.name}
            expected.update(
                release.name + "/" + path.relative_to(release).as_posix()
                for path in release.rglob("*")
            )
            self.assertEqual(actual, expected)
            for info in members:
                self.assertFalse(info.issym() or info.islnk())
                self.assertEqual(
                    (info.uid, info.gid, info.uname, info.gname), (0, 0, "", "")
                )
                path = release / Path(info.name).relative_to(release.name)
                self.assertEqual(
                    info.mode, stat.S_IMODE(path.stat().st_mode), info.name
                )
                if info.isfile():
                    self.assertNotIn(b"NEVER_PACKAGE", tar.extractfile(info).read())
        manifest = json.loads((release / "MANIFEST.json").read_text())
        expected_files = {
            path.relative_to(release).as_posix()
            for path in release.rglob("*")
            if path.is_file()
        } - {"MANIFEST.json", "SHA256SUMS"}
        self.assertEqual(set(manifest["file_sha256"]), expected_files)
        sums = {
            line.split(None, 1)[1].lstrip("* ")
            for line in (release / "SHA256SUMS").read_text().splitlines()
        }
        self.assertEqual(sums, expected_files | {"MANIFEST.json"})
        self.assert_checksums(release)

    def test_git_tag_version_retained_directory_and_no_private_files(self):
        self.git("tag", "v1.2.3")
        if os.name == "posix":
            subprocess.run(
                ["bash", str(self.root / "pack.sh"), "linux", "amd64"],
                cwd=self.base,
                env=self.env,
                capture_output=True,
                text=True,
                timeout=30,
                check=True,
            )
        else:
            self.successful("linux", "amd64")
        release = self.release("release")
        self.assertTrue(release.is_dir())
        self.assertFalse((self.root / "release-v99.88.77-progressive_agent").exists())
        archive = self.archives()
        self.assertEqual(len(archive), 1)
        self.assertIn("x86_64-unknown-linux-musl", archive[0].name)
        appimages = self.appimages()
        checksums = self.appimage_checksums()
        self.assertEqual(len(appimages), 1)
        self.assertEqual(len(checksums), 1)
        self.assertEqual(
            appimages[0].name,
            "release-v1.2.3-progressive_agent-desktop-x86_64.AppImage",
        )
        self.assert_appimage_checksum(appimages[0], checksums[0])
        self.assertIn(
            b"fixture appimage release 1.2.3 x86_64-unknown-linux-gnu",
            appimages[0].read_bytes(),
        )

        runtime_manifest = json.loads(
            (self.root / "desktop/runtime/runtime-manifest.json").read_text()
        )
        self.assertEqual(runtime_manifest["version"], "1.2.3")
        runtime_files = {item["path"]: item["sha256"] for item in runtime_manifest["files"]}
        self.assertEqual(
            runtime_files["progressive-agent"], self.sha(release / "progressive-agent")
        )
        self.assertEqual(
            runtime_files["plugins/webui/webui"],
            self.sha(release / "plugins/webui/webui"),
        )
        self.assertEqual(
            runtime_files["plugins/deepseek/pa-provider-deepseek"],
            self.sha(release / "plugins/deepseek/pa-provider-deepseek"),
        )
        self.assertIn("plugins/deepseek/plugin.json", runtime_files)
        for rel in ("plugins/openai-oauth/pa-provider-openai-oauth", "plugins/openai-oauth/plugin.json"):
            self.assertEqual(runtime_files[rel], self.sha(release / rel))
        self.assertEqual(json.loads((release / "plugins/openai-oauth/plugin.json").read_text())["version"], "1.2.3")
        self.assertEqual((release / "plugins/openai-oauth/pa-provider-openai-oauth").stat().st_mode & 0o777, 0o755)
        for rel in ("plugins/coding-plans/pa-provider-coding-plans", "plugins/coding-plans/plugin.json"):
            self.assertEqual(runtime_files[rel], self.sha(release / rel))
        self.assertEqual(json.loads((release / "plugins/coding-plans/plugin.json").read_text())["version"], "1.2.3")
        self.assertEqual((release / "plugins/coding-plans/pa-provider-coding-plans").stat().st_mode & 0o777, 0o755)
        for rel in ("plugins/browser/pa-browser", "plugins/browser/plugin.json"):
            self.assertEqual(runtime_files[rel], self.sha(release / rel))
        self.assertEqual(json.loads((release / "plugins/browser/plugin.json").read_text())["version"], "1.2.3")
        self.assertEqual((release / "plugins/browser/pa-browser").stat().st_mode & 0o777, 0o755)

        for name in [
            "progressive-agent",
            "plugins/webui/webui",
            "plugins/deepseek/pa-provider-deepseek",
            "plugins/deepseek/plugin.json",
            "LICENSE",
            "THIRD_PARTY_NOTICES.md",
            "README.md",
            "MANIFEST.json",
            "SHA256SUMS",
            "config/default.toml",
            "config/example.toml",
        ]:
            self.assertTrue((release / name).is_file(), name)
        readme = (release / "README.md").read_text()
        self.assertIn("https://github.com/chrindex-lanyan/progressive_agent/releases", readme)
        self.assertIn("~~~bash\n./progressive-agent\n~~~", readme)
        self.assertIn("ingress-token", readme)
        self.assertIn("WebUI login token:", readme)
        self.assertIn("token file:", readme)
        self.assertIn("config/default.toml", readme)
        self.assertIn("config/example.toml", readme)
        self.assertIn("L1+L2", readme)
        self.assertIn("快照 v4", readme)
        self.assertNotIn("快照 v3", readme)
        self.assertIn("下载到本机打开", readme)
        self.assertNotIn("setup_documents.py", readme)
        self.assertNotIn("PA_OFFICE_PREVIEW_HOME", readme)
        for name in ["third_party/licenses", "runtime-licenses", "RUNTIME_NOTICES.md"]:
            self.assertFalse((release / name).exists(), name)
        with tarfile.open(archive[0]) as tar:
            names = tar.getnames()
            self.assertTrue(
                all(n == release.name or n.startswith(release.name + "/") for n in names)
            )
            self.assertTrue(
                all(not x.issym() and not x.islnk() for x in tar.getmembers())
            )
            for info in tar.getmembers():
                self.assertNotIn("local.toml", info.name)
                self.assertNotIn(".progressive-agent", info.name)
                self.assertNotIn("/tmp/", info.name)
                self.assertNotIn("/.env", info.name)
                if info.isfile():
                    self.assertNotIn(b"NEVER_PACKAGE", tar.extractfile(info).read())
        manifest = json.loads((release / "MANIFEST.json").read_text())
        self.assertEqual(
            manifest["file_sha256"]["plugins/deepseek/pa-provider-deepseek"],
            self.sha(release / "plugins/deepseek/pa-provider-deepseek"),
        )
        staged_ds_manifest = json.loads(
            (release / "plugins/deepseek/plugin.json").read_text()
        )
        self.assertEqual(staged_ds_manifest["version"], "1.2.3")
        self.assertEqual(
            manifest["file_sha256"]["plugins/deepseek/plugin.json"],
            self.sha(release / "plugins/deepseek/plugin.json"),
        )
        self.assertIn("1.2.3", json.dumps(manifest))
        self.assertNotIn("99.88.77", release.name)
        self.assertIs(manifest["debug"], False)
        self.assertIs(manifest["license_materials"]["bundled"], False)
        self.assertEqual(
            manifest["license_materials"]["generator"], "scripts/license_inventory.py"
        )
        self.assertTrue(
            any("license texts are not bundled" in note for note in manifest["notes"])
        )
        self.assert_checksums(release)
        calls = self.calls()
        build = next(x for x in calls if x[0] == "build")
        for flag in ["--locked", "--release", "--bins", "--target", "--workspace"]:
            self.assertIn(flag, build)
        self.assertFalse(any("fetch" in call for call in calls))
        root_meta_calls = [
            call for call in calls if call[0] == "metadata" and "--manifest-path" not in call
        ]
        desktop_meta_calls = [
            call for call in calls if call[0] == "metadata" and "--manifest-path" in call
        ]
        self.assertEqual(len(root_meta_calls), 1)
        self.assertEqual(len(desktop_meta_calls), 1)
        tauri_builds = self.tauri_calls()
        self.assertEqual(len(tauri_builds), 1)
        self.assertEqual(tauri_builds[0]["config"], {"version": "1.2.3"})
        self.assertIn("--bundles", tauri_builds[0]["args"])
        self.assertIn("appimage", tauri_builds[0]["args"])
        self.assertIn("--locked", tauri_builds[0]["args"])
        self.assertEqual(
            tauri_builds[0]["args"][
                tauri_builds[0]["args"].index("--target") + 1
            ],
            "x86_64-unknown-linux-gnu",
        )
        self.assertNotIn("--debug", tauri_builds[0]["args"])
        self.assertFalse((self.root / "target/license-inventory").exists())

    def test_debug_pack_uses_debug_profile_and_marks_package(self):
        self.git("tag", "v1.2.3")
        self.successful("linux", "x86_64", "--debug")
        release = self.release("debug")
        self.assertTrue(release.is_dir())
        archive = self.archives()
        self.assertEqual(len(archive), 1)
        self.assertIn("-debug-x86_64-unknown-linux-musl.tar.gz", archive[0].name)
        appimages = self.appimages()
        self.assertEqual(len(appimages), 1)
        self.assertEqual(
            appimages[0].name,
            "release-v1.2.3-progressive_agent-debug-desktop-x86_64.AppImage",
        )
        self.assert_appimage_checksum(appimages[0], self.appimage_checksums()[0])
        self.assertIn(
            b"fixture appimage debug 1.2.3 x86_64-unknown-linux-gnu",
            appimages[0].read_bytes(),
        )
        self.assertIn(
            b"fixture binary debug progressive-agent",
            (release / "progressive-agent").read_bytes(),
        )
        manifest = json.loads((release / "MANIFEST.json").read_text())
        self.assertIs(manifest["debug"], True)
        self.assertTrue(any("debug profile" in note for note in manifest["notes"]))
        readme = (release / "README.md").read_text()
        self.assertIn("debug profile", readme)
        self.assertIn("不要用于发布", readme)
        self.assertFalse((release / "third_party/licenses").exists())
        calls = self.calls()
        build = next(x for x in calls if x[0] == "build")
        self.assertNotIn("--release", build)
        self.assertIn("--debug", self.tauri_calls()[0]["args"])
        self.assertFalse(any("fetch" in call for call in calls))
        self.assert_checksums(release)

    def test_without_tag_fails_without_cargo_fallback(self):
        result = self.run_pack("linux", "x86_64")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("tag", (result.stdout + result.stderr).lower())
        self.assertEqual(self.archives(), [])
        self.assertEqual(self.appimages(), [])
        self.assertFalse((self.base / "cargo-calls.jsonl").exists())

    def test_non_package_directory_is_never_deleted_or_overwritten(self):
        self.git("tag", "v1.2.3")
        out = self.release("release")
        out.mkdir()
        (out / "sentinel").write_text("keep")
        result = self.run_pack("linux", "x86_64")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("MANIFEST.json", result.stderr)
        self.assertEqual((out / "sentinel").read_text(), "keep")
        self.assertEqual(self.archives(), [])
        self.assertEqual(self.appimages(), [])

    def test_repeat_replaces_previous_outputs(self):
        self.git("tag", "v1.2.3")
        self.successful("linux", "x86_64")
        release = self.release("release")
        archive = self.archives()[0]
        appimage = self.appimages()[0]
        checksum = self.appimage_checksums()[0]
        (release / "stale-file").write_text("old package")
        archive.write_bytes(b"old archive")
        appimage.write_bytes(b"old appimage")
        checksum.write_text("old checksum")
        self.successful("linux", "x86_64")
        self.assertFalse((release / "stale-file").exists())
        self.assertTrue((release / "plugins/webui/webui").is_file())
        self.assert_appimage_checksum(appimage, checksum)
        with tarfile.open(archive) as tar:
            self.assertIn(
                release.name + "/plugins/webui/webui", tar.getnames()
            )
        self.assertEqual(len(self.archives()), 1)
        self.assertEqual(len(self.appimages()), 1)

    def test_failed_rebuild_preserves_previous_outputs(self):
        self.git("tag", "v1.2.3")
        self.successful("linux", "x86_64")
        release = self.release("release")
        (release / "sentinel").write_text("keep")
        archive = self.archives()[0]
        appimage = self.appimages()[0]
        checksum = self.appimage_checksums()[0]
        before = (self.sha(archive), self.sha(appimage), checksum.read_text())
        result = self.run_pack("linux", "x86_64", FAKE_BUILD_FAIL="1")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((release / "sentinel").read_text(), "keep")
        self.assertEqual(
            (self.sha(archive), self.sha(appimage), checksum.read_text()), before
        )

    def test_existing_output_symlink_is_refused(self):
        self.git("tag", "v1.2.3")
        sentinel = self.base / "sentinel"
        sentinel.write_text("keep")
        link = (
            self.root
            / "release-v1.2.3-progressive_agent-x86_64-unknown-linux-musl.tar.gz"
        )
        link.symlink_to(sentinel)
        result = self.run_pack("linux", "x86_64")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("symlink", result.stderr.lower())
        self.assertEqual(sentinel.read_text(), "keep")
        self.assertTrue(link.is_symlink())
        self.assertFalse(any(call[0] == "build" for call in self.calls()))

    def test_debug_and_release_names_do_not_collide(self):
        self.git("tag", "v1.2.3")
        self.successful("linux", "x86_64")
        self.successful("linux", "x86_64", "--debug")
        self.assertEqual(len(self.archives()), 2)
        self.assertEqual(len(self.appimages()), 2)
        self.assertEqual(len(self.appimage_checksums()), 2)
        self.assertTrue((self.release("release") / "progressive-agent").is_file())
        self.assertTrue((self.release("debug") / "progressive-agent").is_file())

    def test_build_failure_does_not_publish_archive(self):
        self.git("tag", "v1.2.3")
        self.assertNotEqual(
            self.run_pack("linux", "x86_64", FAKE_BUILD_FAIL="1").returncode, 0
        )
        self.assertEqual(self.archives(), [])
        self.assertEqual(self.appimages(), [])

    def test_missing_webui_does_not_publish_archive(self):
        self.git("tag", "v1.2.3")
        self.assertNotEqual(
            self.run_pack("linux", "x86_64", FAKE_MISSING_WEBUI="1").returncode, 0
        )
        self.assertEqual(self.archives(), [])
        self.assertEqual(self.appimages(), [])

    def test_invalid_tag_and_unsupported_target_are_rejected(self):
        self.git("tag", "release/not-a-version")
        self.assertNotEqual(self.run_pack("linux", "x86_64").returncode, 0)
        self.assertNotEqual(self.run_pack("windows", "x86_64").returncode, 0)
        self.assertNotEqual(self.run_pack("linux", "mips").returncode, 0)
        self.assertEqual(self.archives(), [])
        self.assertEqual(self.appimages(), [])

    def test_tag_without_v_gnu_and_output_parent(self):
        self.git("tag", "2.3.4-rc.1")
        out = self.base / "separate output"
        self.successful("linux-gnu", "x64", PACK_OUT_DIR=str(out))
        self.assertTrue((out / "release-v2.3.4-rc.1-progressive_agent").is_dir())
        self.assertEqual(
            len(list(out.glob("*x86_64-unknown-linux-gnu.tar.gz"))), 1
        )
        self.assertEqual(
            len(list(out.glob("release-v2.3.4-rc.1-progressive_agent-desktop-x86_64.AppImage"))),
            1,
        )

    def test_arm64_alias_only_changes_explicit_target(self):
        self.git("tag", "v1.2.3")
        self.successful("linux-musl", "arm64")
        self.assertEqual(
            len(list(self.root.glob("*aarch64-unknown-linux-musl.tar.gz"))), 1
        )
        appimages = list(self.root.glob("*-desktop-aarch64.AppImage"))
        self.assertEqual(len(appimages), 1)
        tauri_args = self.tauri_calls()[0]["args"]
        self.assertIn("--target", tauri_args)
        self.assertEqual(
            tauri_args[tauri_args.index("--target") + 1],
            "aarch64-unknown-linux-gnu",
        )

    def test_dirty_metadata_does_not_publish_untracked_names(self):
        self.git("tag", "v1.2.3")
        self.write("private-workspace-note-DO_NOT_PUBLISH", "private local content")
        self.successful("linux", "x86_64")
        release = self.release("release")
        manifest = json.loads((release / "MANIFEST.json").read_text())
        self.assertTrue(manifest["dirty"])
        self.assertGreater(manifest["dirty_entry_count"], 0)
        self.assertNotIn("dirty_status", manifest)
        self.assertNotIn("DO_NOT_PUBLISH", json.dumps(manifest))

    def test_webui_ships_as_independent_native_plugin(self):
        self.git("tag", "v1.2.3")
        self.successful("linux", "x86_64")
        release = self.release("release")
        plugin = release / "plugins/webui/webui"
        self.assertEqual(plugin.stat().st_mode & 0o111, 0o111)
        self.assertFalse((release / "webui").exists())
        self.assertFalse((release / "plugins/debug-ui").exists())
        manifest = json.loads((release / "MANIFEST.json").read_text())
        self.assertNotIn("plugins/debug-ui/debug-ui", manifest["file_sha256"])
        readme = (release / "README.md").read_text()
        self.assertIn("无需 Python、venv", readme)
        self.assertNotIn("wheelhouse", readme)
        self.assertNotIn("debug-ui", readme)
        self.assertIn("唯一的预置 UI", readme)
        self.assertIn("缺失时启动/验收必须失败", readme)
        self.assertIn("plugins/webui/webui", (release / "SHA256SUMS").read_text())
        with tarfile.open(self.archives()[0]) as tar:
            self.assertIn(release.name + "/plugins/webui/webui", tar.getnames())

    def test_core_cannot_own_the_webui_binary(self):
        self.git("tag", "v1.2.3")
        result = self.run_pack("linux", "x86_64", FAKE_CORE_OWNS_PLUGIN="1")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("plugins/webui/Cargo.toml", result.stderr)
        self.assertEqual(self.archives(), [])
        self.assertEqual(self.appimages(), [])

    def test_explicit_rc_clean_untagged_builds_from_head_without_cargo_version(self):
        head = self.git("rev-parse", "HEAD")
        self.assertEqual(self.git("tag", "--list"), "")
        self.successful("linux", "x86_64", "--rc-version", "0.2.0-rc.1")
        release = self.rc_release()
        self.assertTrue(release.is_dir())
        archive = self.archives()
        self.assertEqual(len(archive), 1)
        self.assertEqual(
            archive[0].name,
            "release-v0.2.0-rc.1-progressive_agent-x86_64-unknown-linux-musl.tar.gz",
        )
        appimages = self.appimages()
        self.assertEqual(len(appimages), 1)
        self.assertEqual(
            appimages[0].name,
            "release-v0.2.0-rc.1-progressive_agent-desktop-x86_64.AppImage",
        )
        self.assert_appimage_checksum(appimages[0], self.appimage_checksums()[0])
        self.assertEqual(self.tauri_calls()[0]["config"], {"version": "0.2.0-rc.1"})
        self.assertEqual(self.git("status", "--porcelain=v1"), "")
        manifest = json.loads((release / "MANIFEST.json").read_text())
        self.assertEqual(manifest["release_version"], "v0.2.0-rc.1")
        self.assertEqual(manifest["normalized_version"], "0.2.0-rc.1")
        self.assertEqual(manifest["version_source"], "explicit_rc")
        self.assertEqual(manifest["head_commit"], head)
        self.assertTrue(manifest["head_commit"])
        self.assertIsNone(manifest["git_tag"])
        self.assertIsNone(manifest["tag_commit"])
        self.assertFalse(manifest["head_matches_tag"])
        self.assertFalse(manifest["exact_tag_source"])
        self.assertFalse(manifest["dirty"])
        self.assertEqual(manifest["dirty_entry_count"], 0)
        self.assertEqual(manifest["package_directory"], release.name)
        self.assertEqual(manifest["archive"], archive[0].name)
        packaged_readme = (release / "README.md").read_text()
        self.assertIn("0.2.0-rc.1", packaged_readme)
        self.assertIn("非稳定预发布 RC", packaged_readme)
        self.assertIn("显式“发现模型”", packaged_readme)
        self.assertIn("0600 权限的明文托管文件", packaged_readme)
        self.assertIn("未加密", packaged_readme)
        self.assertNotIn("99.88.77", json.dumps(manifest))
        self.assertEqual(self.git("rev-parse", "HEAD"), head)
        self.assertEqual(self.git("tag", "--list"), "")
        self.assert_checksums(release)
        with tarfile.open(archive[0]) as tar:
            names = tar.getnames()
            self.assertTrue(
                all(
                    name == release.name or name.startswith(release.name + "/")
                    for name in names
                )
            )
            self.assertTrue(
                all(not info.issym() and not info.islnk() for info in tar.getmembers())
            )
            for info in tar.getmembers():
                self.assertNotIn(
                    b"NEVER_PACKAGE",
                    tar.extractfile(info).read() if info.isfile() else b"",
                )
        self.assert_rc_archive_closed(release, archive[0])

    def test_stable_without_rc_keeps_tag_only_version_source(self):
        self.git("tag", "v2.3.4")
        head = self.git("rev-parse", "HEAD")
        self.successful("linux", "x86_64")
        release = self.root / "release-v2.3.4-progressive_agent"
        self.assertTrue(release.is_dir())
        manifest = json.loads((release / "MANIFEST.json").read_text())
        self.assertEqual(manifest["release_version"], "v2.3.4")
        self.assertEqual(manifest["version_source"], "git_tag")
        self.assertEqual(manifest["git_tag"], "v2.3.4")
        self.assertEqual(manifest["tag_commit"], head)
        self.assertEqual(manifest["head_commit"], head)
        self.assertTrue(manifest["head_matches_tag"])
        self.assertTrue(manifest["exact_tag_source"])
        self.assertNotIn("99.88.77", json.dumps(manifest))
        self.assertEqual(self.git("tag", "--list"), "v2.3.4")

    def test_explicit_rc_never_invokes_tag_describe_or_tag_commands(self):
        real_git = shutil.which("git", path=os.defpath)
        self.write_fake(
            "git",
            f"""import json,os,sys
with open(os.environ['FIXTURE_GIT_CALLS'],'a') as stream:
 stream.write(json.dumps(sys.argv[1:])+'\\n')
os.execv({real_git!r},['git',*sys.argv[1:]])
""",
        )
        log = self.base / "git-calls.jsonl"
        self.successful(
            "linux",
            "x86_64",
            "--rc-version",
            "0.2.0-rc.1",
            FIXTURE_GIT_CALLS=str(log),
        )
        calls = [json.loads(line) for line in log.read_text().splitlines()]
        self.assertTrue(calls)
        self.assertFalse(
            any("describe" in call or "tag" in call for call in calls), calls
        )

    def test_explicit_rc_rechecks_clean_head_after_build(self):
        result = self.run_pack(
            "linux", "x86_64", "--rc-version", "0.2.0-rc.1", FAKE_DIRTY_DURING_BUILD="1"
        )
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("clean", (result.stdout + result.stderr).lower())
        self.assertTrue((self.root / "untracked-build-change").is_file())
        self.assertEqual(self.archives(), [])
        self.assertEqual(self.appimages(), [])
        self.assertFalse(self.rc_release().exists())

    def test_explicit_rc_rechecks_clean_head_after_tauri_build(self):
        result = self.run_pack(
            "linux",
            "x86_64",
            "--rc-version",
            "0.2.0-rc.1",
            FAKE_DIRTY_DURING_TAURI_BUILD="1",
        )
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("clean", (result.stdout + result.stderr).lower())
        self.assertTrue((self.root / "untracked-tauri-change").is_file())
        self.assertEqual(self.archives(), [])
        self.assertEqual(self.appimages(), [])
        self.assertFalse(self.rc_release().exists())

    def test_explicit_rc_rejects_stable_missing_prerelease_and_malformed_versions(self):
        for version in [
            "0.2.0",
            "0.2.0+build.7",
            "0.2",
            "release-not-semver",
            "v0.2.0-rc.1",
            " 0.2.0-rc.1",
        ]:
            with self.subTest(version=version):
                result = self.run_pack("linux", "x86_64", "--rc-version", version)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("rc", (result.stdout + result.stderr).lower())
                self.assertEqual(self.archives(), [])
                self.assertEqual(self.appimages(), [])
                self.assertFalse((self.base / "cargo-calls.jsonl").exists())
                self.assertFalse(self.rc_release().exists())

    def test_explicit_rc_rejects_dirty_worktree(self):
        self.write("dirty-local-note-DO_NOT_PACKAGE", "private content")
        result = self.run_pack("linux", "x86_64", "--rc-version", "0.2.0-rc.1")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("clean", (result.stdout + result.stderr).lower())
        self.assertEqual(self.archives(), [])
        self.assertEqual(self.appimages(), [])
        self.assertFalse((self.base / "cargo-calls.jsonl").exists())
        self.assertFalse(self.rc_release().exists())

    def test_explicit_rc_rejects_missing_head(self):
        shutil.rmtree(self.root / ".git")
        self.git("init", "-q")
        result = self.run_pack("linux", "x86_64", "--rc-version", "0.2.0-rc.1")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("head", (result.stdout + result.stderr).lower())
        self.assertEqual(self.archives(), [])
        self.assertEqual(self.appimages(), [])
        self.assertFalse((self.base / "cargo-calls.jsonl").exists())
        self.assertFalse(self.rc_release().exists())

    def test_explicit_rc_ignores_reachable_tag_and_never_moves_tags(self):
        self.git("tag", "v9.9.9")
        self.successful("linux", "x86_64", "--rc-version", "0.2.0-rc.1")
        release = self.rc_release()
        self.assertTrue(release.is_dir())
        manifest = json.loads((release / "MANIFEST.json").read_text())
        self.assertEqual(manifest["release_version"], "v0.2.0-rc.1")
        self.assertIsNone(manifest["git_tag"])
        self.assertIsNone(manifest["tag_commit"])
        self.assertEqual(self.git("tag", "--list"), "v9.9.9")
        self.assertFalse((self.root / "release-v9.9.9-progressive_agent").exists())

    def test_explicit_rc_repeat_replaces_outputs(self):
        self.successful("linux", "x86_64", "--rc-version", "0.2.0-rc.1")
        release = self.rc_release()
        archive = self.archives()[0]
        appimage = self.appimages()[0]
        checksum = self.appimage_checksums()[0]
        (release / "stale-file").write_text("old rc package")
        archive.write_bytes(b"old rc archive")
        result = self.successful(
            "linux", "x86_64", "--rc-version", "0.2.0-rc.1"
        )
        self.assertFalse((release / "stale-file").exists())
        self.assertTrue((release / "plugins/webui/webui").is_file())
        self.assert_appimage_checksum(appimage, checksum)
        self.assertEqual(len(self.archives()), 1)
        self.assertEqual(len(self.appimages()), 1)
        self.assertEqual(len(self.calls()) > 0, True)
        self.assertIn("release directory:", result.stdout)

    def test_package_webui_skips_desktop_and_works_without_tauri(self):
        self.git("tag", "v1.2.3")
        self.successful("linux", "x86_64", "--package", "webui", FAKE_NO_TAURI="1")
        self.assertTrue(self.release("release").is_dir())
        self.assertEqual(len(self.archives()), 1)
        self.assertEqual(self.appimages(), [])
        self.assertEqual(self.appimage_checksums(), [])
        calls = self.calls()
        self.assertFalse(any(call[0] == "tauri" for call in calls))
        self.assertEqual(sum(call[0] == "metadata" for call in calls), 1)

    def test_package_desktop_builds_only_appimage_without_tarball(self):
        self.git("tag", "v1.2.3")
        result = self.successful("linux", "x86_64", "--package", "desktop")
        self.assertFalse(self.release("release").exists())
        self.assertEqual(self.archives(), [])
        self.assertEqual(len(self.appimages()), 1)
        self.assertEqual(len(self.appimage_checksums()), 1)
        self.assert_appimage_checksum(self.appimages()[0], self.appimage_checksums()[0])
        self.assertIn("desktop appimage:", result.stdout)
        self.assertNotIn("release directory:", result.stdout)

    def test_missing_tauri_cli_fails_preflight_before_cargo_build(self):
        self.git("tag", "v1.2.3")
        result = self.run_pack("linux", "x86_64", FAKE_NO_TAURI="1")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--package webui", result.stderr)
        self.assertIn("desktop/README.md", result.stderr)
        self.assertFalse(any(call[0] == "build" for call in self.calls()))
        self.assertEqual(self.archives(), [])
        self.assertEqual(self.appimages(), [])
        self.assertFalse(self.release("release").exists())

    def test_tauri_build_failure_leaves_no_published_outputs(self):
        self.git("tag", "v1.2.3")
        result = self.run_pack("linux", "x86_64", FAKE_TAURI_BUILD_FAIL="1")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cargo tauri build failed", result.stderr)
        self.assertFalse(self.release("release").exists())
        self.assertEqual(self.archives(), [])
        self.assertEqual(self.appimages(), [])
        self.assertEqual(self.appimage_checksums(), [])

    def test_existing_appimage_or_checksum_files_are_replaced(self):
        self.git("tag", "v1.2.3")
        for existing_name in [
            "release-v1.2.3-progressive_agent-desktop-x86_64.AppImage",
            "release-v1.2.3-progressive_agent-desktop-x86_64.AppImage.sha256",
        ]:
            with self.subTest(existing=existing_name):
                sentinel = self.root / existing_name
                sentinel.write_text("old output")
                self.successful("linux", "x86_64", "--package", "desktop")
                self.assertNotEqual(sentinel.read_text(), "old output")
                self.assert_appimage_checksum(
                    self.appimages()[0], self.appimage_checksums()[0]
                )
                for path in (
                    *self.appimages(),
                    *self.appimage_checksums(),
                ):
                    path.unlink()

    @staticmethod
    def _fake_type2_plugin_image(runtime_machine: int = 62) -> tuple[bytes, bytes]:
        header = bytearray(64)
        header[:4] = b"\x7fELF"
        header[4] = 2
        header[5] = 1
        header[6] = 1
        header[18:20] = runtime_machine.to_bytes(2, "little")
        header[0x28:0x30] = (64).to_bytes(8, "little")
        header[0x3A:0x3C] = (64).to_bytes(2, "little")
        header[0x3C:0x3E] = (2).to_bytes(2, "little")
        runtime = bytes(header) + b"\0" * (64 * 2)
        return runtime, runtime + b"hsqs1" + b"fake squashfs"

    def test_cached_plugin_image_seeds_persistent_appimage_runtime_cache(self):
        self.git("tag", "v1.2.3")
        runtime, image = self._fake_type2_plugin_image()
        cache_image = (
            self.base
            / ".cache/tauri/linuxdeploy-plugin-appimage-x86_64/linuxdeploy-plugin-appimage.AppImage"
        )
        cache_image.parent.mkdir(parents=True, exist_ok=True)
        cache_image.write_bytes(image)
        self.successful(
            "linux",
            "x86_64",
            "--package",
            "desktop",
            APPIMAGETOOL_RUNTIME_FILE="",
        )
        runtime_info = self.tauri_calls()[0]["runtime"]
        self.assertIsNotNone(runtime_info)
        self.assertTrue(runtime_info["exists"])
        self.assertEqual(runtime_info["size"], len(runtime))
        self.assertEqual(runtime_info["sha256"], hashlib.sha256(runtime).hexdigest())
        cached = self.base / ".cache/progressive-agent/appimage-runtime-x86_64"
        self.assertEqual(cached.read_bytes(), runtime)

    def test_persistent_appimage_runtime_cache_avoids_plugin_extraction(self):
        self.git("tag", "v1.2.3")
        runtime, _ = self._fake_type2_plugin_image()
        cached = self.base / ".cache/progressive-agent/appimage-runtime-x86_64"
        cached.parent.mkdir(parents=True, exist_ok=True)
        cached.write_bytes(runtime)
        self.successful(
            "linux",
            "x86_64",
            "--package",
            "desktop",
            APPIMAGETOOL_RUNTIME_FILE="",
        )
        runtime_info = self.tauri_calls()[0]["runtime"]
        self.assertTrue(runtime_info["exists"])
        self.assertEqual(runtime_info["sha256"], hashlib.sha256(runtime).hexdigest())

    def test_appimage_runtime_env_override_is_preserved(self):
        self.git("tag", "v1.2.3")
        runtime, _ = self._fake_type2_plugin_image()
        fixture_runtime = self.base / "custom-runtime"
        fixture_runtime.write_bytes(runtime)
        self.successful(
            "linux",
            "x86_64",
            "--package",
            "desktop",
            APPIMAGETOOL_RUNTIME_FILE=str(fixture_runtime),
        )
        runtime_info = self.tauri_calls()[0]["runtime"]
        self.assertTrue(runtime_info["exists"])
        self.assertEqual(runtime_info["sha256"], hashlib.sha256(runtime).hexdigest())

    def test_stale_appimage_in_bundle_dir_is_cleaned_before_tauri_build(self):
        self.git("tag", "v1.2.3")
        bundle_dir = (
            self.desktop_target
            / "x86_64-unknown-linux-gnu"
            / "release"
            / "bundle"
            / "appimage"
        )
        bundle_dir.mkdir(parents=True, exist_ok=True)
        stale = bundle_dir / "Progressive Agent_0.1.0_amd64.AppImage"
        stale.write_bytes(b"stale old version")
        self.successful("linux", "x86_64")
        self.assertFalse(stale.exists())
        self.assertIn(
            b"fixture appimage release 1.2.3 x86_64-unknown-linux-gnu",
            self.appimages()[0].read_bytes(),
        )

    def test_tauri_missing_or_multiple_appimages_fail_closed(self):
        self.git("tag", "v1.2.3")
        for flag in ("FAKE_TAURI_NO_OUTPUT", "FAKE_TAURI_MULTI_OUTPUT"):
            with self.subTest(flag=flag):
                result = self.run_pack("linux", "x86_64", **{flag: "1"})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("expected exactly one built AppImage", result.stderr)
                self.assertEqual(self.archives(), [])
                self.assertEqual(self.appimages(), [])

    def test_debug_build_stages_both_debug_pa_helpers_instead_of_stale_release_helper(self):
        self.git("tag", "v1.2.3")
        self.write("plugins/ssh/plugin.json", '{"id":"ssh"}\n')
        stale_release_helper = (
            self.root / "target/x86_64-unknown-linux-musl/release/pa-helper"
        )
        stale_release_helper.parent.mkdir(parents=True, exist_ok=True)
        stale_release_helper.write_bytes(b"STALE_RELEASE_HELPER")
        self.successful(
            "linux",
            "x86_64",
            "--debug",
            "--package",
            "desktop",
            FAKE_WITH_SSH_HELPER="1",
        )
        staged_x64 = (
            self.root / "desktop/runtime/plugins/ssh/helpers/x86_64/pa-helper"
        )
        staged_arm64 = (
            self.root / "desktop/runtime/plugins/ssh/helpers/aarch64/pa-helper"
        )
        self.assertTrue(staged_x64.is_file())
        self.assertTrue(staged_arm64.is_file())
        self.assertEqual(
            staged_x64.read_bytes(),
            b"fixture binary debug pa-helper x86_64-unknown-linux-musl",
        )
        self.assertEqual(
            staged_arm64.read_bytes(),
            b"fixture binary debug pa-helper aarch64-unknown-linux-musl",
        )
        staged_ssh_manifest = json.loads(
            (self.root / "desktop/runtime/plugins/ssh/plugin.json").read_text(encoding="utf-8")
        )
        self.assertEqual(staged_ssh_manifest["version"], "1.2.3")

    def test_cross_arm64_stages_both_aarch64_and_x86_64_pa_helpers(self):
        self.git("tag", "v1.2.3")
        self.write("plugins/ssh/plugin.json", '{"id":"ssh"}\n')
        self.successful(
            "linux-musl",
            "arm64",
            "--package",
            "desktop",
            FAKE_WITH_SSH_HELPER="1",
        )
        staged_x64 = (
            self.root / "desktop/runtime/plugins/ssh/helpers/x86_64/pa-helper"
        )
        staged_arm64 = (
            self.root / "desktop/runtime/plugins/ssh/helpers/aarch64/pa-helper"
        )
        self.assertTrue(staged_x64.is_file())
        self.assertTrue(staged_arm64.is_file())
        self.assertEqual(
            staged_x64.read_bytes(),
            b"fixture binary release pa-helper x86_64-unknown-linux-musl",
        )
        self.assertEqual(
            staged_arm64.read_bytes(),
            b"fixture binary release pa-helper aarch64-unknown-linux-musl",
        )

    def test_desktop_staging_ignores_ambient_overrides_stale_cross_arch_helper_and_leftover_plugins(
        self,
    ):
        self.git("tag", "v1.2.3")
        self.write("plugins/ssh/plugin.json", '{"id":"ssh"}\n')
        # Plant a stale cross-arch release helper and an extraneous plugin file
        stale_arm = (
            self.root / "target/aarch64-unknown-linux-musl/release/pa-helper"
        )
        stale_arm.parent.mkdir(parents=True, exist_ok=True)
        stale_arm.write_bytes(b"STALE_ARM_HELPER")
        leftover = self.root / "desktop/runtime/plugins/leftover/junk.txt"
        leftover.parent.mkdir(parents=True, exist_ok=True)
        leftover.write_text("stale", encoding="utf-8")
        bogus_helper = self.root / "bogus-helper"
        bogus_helper.write_bytes(b"AMBIENT_BOGUS_HELPER")

        self.successful(
            "linux",
            "x86_64",
            "--debug",
            "--package",
            "desktop",
            FAKE_WITH_SSH_HELPER="1",
            PA_HELPER_X86_64=str(bogus_helper),
            PA_HELPER_AARCH64=str(bogus_helper),
            PA_SSH_PLUGIN="/nonexistent/ambient-ssh",
            CARGO_BUILD_TARGET="x86_64-unknown-linux-musl",
        )
        self.assertFalse(leftover.exists())
        staged_x64 = (
            self.root / "desktop/runtime/plugins/ssh/helpers/x86_64/pa-helper"
        )
        staged_arm = (
            self.root / "desktop/runtime/plugins/ssh/helpers/aarch64/pa-helper"
        )
        self.assertEqual(
            staged_x64.read_bytes(),
            b"fixture binary debug pa-helper x86_64-unknown-linux-musl",
        )
        self.assertEqual(
            staged_arm.read_bytes(),
            b"fixture binary debug pa-helper aarch64-unknown-linux-musl",
        )

    def test_webui_tarball_bundles_ssh_plugin_and_both_musl_pa_helpers(self):
        self.git("tag", "v1.2.3")
        self.write("plugins/ssh/plugin.json", '{"id":"ssh","version":"0.0.1"}\n')
        self.successful(
            "linux-gnu",
            "x86_64",
            "--package",
            "webui",
            FAKE_WITH_SSH_HELPER="1",
        )
        archives = self.archives()
        self.assertEqual(len(archives), 1)
        prefix = "release-v1.2.3-progressive_agent"
        with tarfile.open(archives[0], "r:gz") as tf:
            names = set(tf.getnames())
            self.assertIn(f"{prefix}/plugins/ssh/pa-workspace-ssh", names)
            self.assertIn(f"{prefix}/plugins/ssh/plugin.json", names)
            self.assertIn(f"{prefix}/plugins/ssh/helpers/x86_64/pa-helper", names)
            self.assertIn(f"{prefix}/plugins/ssh/helpers/aarch64/pa-helper", names)
            manifest = json.loads(
                tf.extractfile(f"{prefix}/plugins/ssh/plugin.json").read().decode("utf-8")
            )
            self.assertEqual(manifest["version"], "1.2.3")
            # Even on linux-gnu, both bundled helpers are built from static musl targets.
            self.assertEqual(
                tf.extractfile(f"{prefix}/plugins/ssh/helpers/x86_64/pa-helper").read(),
                b"fixture binary release pa-helper x86_64-unknown-linux-musl",
            )
            self.assertEqual(
                tf.extractfile(f"{prefix}/plugins/ssh/helpers/aarch64/pa-helper").read(),
                b"fixture binary release pa-helper aarch64-unknown-linux-musl",
            )

    def test_missing_helper_musl_target_fails_preflight_and_explicit_override_succeeds(self):
        self.git("tag", "v1.2.3")
        self.write("plugins/ssh/plugin.json", '{"id":"ssh"}\n')
        result = self.run_pack(
            "linux",
            "x86_64",
            "--package",
            "webui",
            FAKE_WITH_SSH_HELPER="1",
            FAKE_MISSING_HELPER_TARGETS="aarch64-unknown-linux-musl",
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("rustup target add aarch64-unknown-linux-musl", result.stderr)
        self.assertFalse(any(call[0] == "build" for call in self.calls()))

        # Explicit --helper-aarch64 override satisfies the missing cross target.
        prebuilt_arm = self.base / "prebuilt-arm-helper"
        prebuilt_arm.write_bytes(b"prebuilt-arm64-musl-helper")
        self.successful(
            "linux",
            "x86_64",
            "--package",
            "webui",
            "--helper-aarch64",
            str(prebuilt_arm),
            FAKE_WITH_SSH_HELPER="1",
            FAKE_MISSING_HELPER_TARGETS="aarch64-unknown-linux-musl",
        )
        staged_arm = (
            self.root / "release-v1.2.3-progressive_agent/plugins/ssh/helpers/aarch64/pa-helper"
        )
        self.assertEqual(staged_arm.read_bytes(), b"prebuilt-arm64-musl-helper")

    def test_missing_linux_gtk_pkg_config_fails_preflight_before_cargo_build(self):
        self.git("tag", "v1.2.3")
        result = self.run_pack(
            "linux",
            "x86_64",
            FAKE_MISSING_PKG_CONFIG="glib-2.0,gdk-3.0,dbus-1,webkit2gtk-4.1",
        )
        self.assertNotEqual(result.returncode, 0)
        for mod in ("glib-2.0", "gdk-3.0", "dbus-1", "webkit2gtk-4.1"):
            self.assertIn(mod, result.stderr)
        self.assertIn("libgtk-3-dev", result.stderr)
        self.assertIn("libdbus-1-dev", result.stderr)
        self.assertIn("--package webui", result.stderr)
        self.assertFalse(any(call[0] == "build" for call in self.calls()))
        self.assertEqual(self.archives(), [])
        self.assertEqual(self.appimages(), [])


if __name__ == "__main__":
    unittest.main(verbosity=2)

