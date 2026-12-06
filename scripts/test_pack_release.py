#!/usr/bin/env python3
"""Isolated packaging contract tests. Never tags or commits the real repository."""
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest

sys.dont_write_bytecode=True
ROOT=Path(__file__).resolve().parents[1]
sys.path.insert(0,str(ROOT/'scripts'))


class PortablePackTests(unittest.TestCase):
    def test_help_and_extra_arguments(self):
        entry = [sys.executable, str(ROOT / 'scripts' / 'pack_release.py')]
        with tempfile.TemporaryDirectory() as work:
            help_result = subprocess.run([*entry, '--help'], cwd=work, capture_output=True, text=True, timeout=30)
            self.assertEqual(help_result.returncode, 0, help_result.stderr)
            self.assertIn('--debug', help_result.stdout)
            result = subprocess.run([*entry, 'linux', 'x86_64', 'extra'], cwd=work, capture_output=True, timeout=30)
            self.assertNotEqual(result.returncode, 0)

    def test_archive_equal_size_content_tampering_is_rejected(self):
        import pack_release

        name = 'release-v1.2.3-progressive_agent'
        with tempfile.TemporaryDirectory() as work:
            archive = Path(work) / 'tampered.tar.gz'
            with tarfile.open(archive, 'w:gz') as tar:
                directory = tarfile.TarInfo(name)
                directory.type, directory.mode = tarfile.DIRTYPE, 0o755
                tar.addfile(directory)
                payload = tarfile.TarInfo(name + '/payload')
                payload.size, payload.mode = 4, 0o644
                tar.addfile(payload, io.BytesIO(b'evil'))
            expected = {'payload': pack_release.StagedFile(hashlib.sha256(b'good').hexdigest(), 4, 0o644)}
            with self.assertRaisesRegex(pack_release.PackError, 'SHA-256'):
                pack_release._verify_tar(archive, name, expected)


class PackTests(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory(prefix='pack-contract-')
        self.base=Path(self.tmp.name)
        self.root=self.base/'project with spaces';self.root.mkdir()
        (self.root/'scripts').mkdir()
        for name in ['pack.sh','scripts/pack_release.py','scripts/license_inventory.py']:
            shutil.copy2(ROOT/name,self.root/name)
        (self.root/'Cargo.toml').write_text('[package]\nname="progressive_agent"\nversion="99.88.77"\n')
        (self.root/'Cargo.lock').write_text('fixture lock\n')
        (self.root/'LICENSE').write_text('fixture MIT\n')
        (self.root/'THIRD_PARTY_NOTICES.md').write_text('fixture third party\n')
        (self.root/'config').mkdir();(self.root/'config/example.toml').write_text('max_clients=4\n')
        self.write('config/local.toml','TOKEN=NEVER_PACKAGE')
        self.write('.progressive-agent/secret','NEVER_PACKAGE')
        self.write('tmp/cache/secret','NEVER_PACKAGE')
        self.write('.env','NEVER_PACKAGE')
        self.write('.gitignore','release-*/\n*.tar.gz\ntarget*/\nconfig/local.toml\n.progressive-agent/\ntmp/\n.env\n')
        self.write('plugins/python-deepseek/run.py', '# DeepSeek preset fixture\n')
        self.write('scripts/setup_documents.py', '# Optional document setup fixture\n')
        self.write('plugins/python-documents/run.py', '# Document preset fixture\n')
        self.write('plugins/python-documents/requirements.txt', '# Document environment fixture\n')
        self.write('plugins/python-pdf-preview/run.py', '# PDF preview worker fixture\n')
        self.write('plugins/python-pdf-preview/test_plugin.py', 'NEVER_PACKAGE')
        self.write('plugins/webui/Cargo.toml', '[package]\nname="pa-webui"\nversion="99.88.77"\n')
        self.target=self.base/'custom cargo output'
        self.fake=self.base/'fake-bin';self.fake.mkdir()
        self.write_fake('cargo',r'''import json,os,pathlib,sys
root=pathlib.Path(os.environ['FIXTURE_ROOT']);target=pathlib.Path(os.environ['FIXTURE_TARGET']);args=sys.argv[1:]
with open(os.environ['FIXTURE_CALLS'],'a') as f:f.write(json.dumps(args)+'\n')
if 'metadata' in args:
 packages=[]
 for name,manifest,binary in [('progressive_agent','Cargo.toml','progressive-agent'),('pa-webui','plugins/webui/Cargo.toml','webui')]:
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
 names=['progressive-agent'] if os.environ.get('FAKE_MISSING_WEBUI') else ['progressive-agent','webui']
 for name in names:
  p=out/name;p.write_bytes(('fixture binary '+profile+' '+name).encode());p.chmod(0o755)
else:raise SystemExit(3)
''')
        self.write_fake('rustc',"import sys\nprint('rustc 1.95.0 (fixture)\\nhost: x86_64-unknown-linux-gnu\\nrelease: 1.95.0')\n")
        self.env={'PATH':str(self.fake)+os.pathsep+os.defpath,'HOME':str(self.base),'GIT_CONFIG_NOSYSTEM':'1','GIT_CONFIG_GLOBAL':os.devnull,'GIT_TERMINAL_PROMPT':'0','FIXTURE_ROOT':str(self.root),'FIXTURE_TARGET':str(self.target),'FIXTURE_CALLS':str(self.base/'cargo-calls.jsonl')}
        self.git('init','-q');self.git('add','pack.sh','scripts','plugins','Cargo.toml','Cargo.lock','LICENSE','THIRD_PARTY_NOTICES.md','config/example.toml','.gitignore')
        self.git('-c','user.name=Pack Test','-c','user.email=pack@example.invalid','-c','commit.gpgsign=false','-c','core.hooksPath='+os.devnull,'commit','-qm','fixture')

    def tearDown(self):self.tmp.cleanup()
    def write(self,name,text):
        p=self.root/name;p.parent.mkdir(parents=True,exist_ok=True);p.write_text(text)
    def write_fake(self,name,body):
        p=self.fake/name;p.write_text('#!'+sys.executable+'\n'+body);p.chmod(0o755)
    def git(self,*args):return subprocess.run(['git',*args],cwd=self.root,env=self.env,check=True,capture_output=True,text=True).stdout.strip()
    @staticmethod
    def sha(p):return hashlib.sha256(p.read_bytes()).hexdigest()
    def run_pack(self,*args,**env):
        merged={**self.env,**env}
        return subprocess.run([sys.executable, str(self.root/'scripts/pack_release.py'), *args],
                              cwd=self.base, env=merged, capture_output=True, text=True, timeout=30)
    def successful(self,*args,**env):
        result=self.run_pack(*args,**env);self.assertEqual(result.returncode,0,result.stdout+result.stderr);return result
    def archives(self):return list(self.root.glob('*.tar.gz'))
    def calls(self):
        path=self.base/'cargo-calls.jsonl'
        return [] if not path.exists() else [json.loads(s) for s in path.read_text().splitlines()]
    def release(self,name):
        return self.root/('release-v1.2.3-progressive_agent'+('-debug' if name=='debug' else ''))
    def rc_release(self,version='0.2.0-rc.1'):
        return self.root/('release-v'+version+'-progressive_agent')
    def assert_checksums(self,release):
        for line in (release/'SHA256SUMS').read_text().splitlines():
            digest,name=line.split(None,1);self.assertEqual(self.sha(release/name.lstrip('* ')),digest)

    def assert_rc_archive_closed(self,release,archive):
        import stat
        with tarfile.open(archive) as tar:
            members=tar.getmembers()
            actual={info.name.rstrip('/') for info in members}
            expected={release.name}
            expected.update(release.name+'/'+path.relative_to(release).as_posix()
                            for path in release.rglob('*'))
            self.assertEqual(actual,expected)
            for info in members:
                self.assertFalse(info.issym() or info.islnk())
                self.assertEqual((info.uid,info.gid,info.uname,info.gname),(0,0,'',''))
                path=release/Path(info.name).relative_to(release.name)
                self.assertEqual(info.mode,stat.S_IMODE(path.stat().st_mode),info.name)
                if info.isfile():
                    self.assertNotIn(b'NEVER_PACKAGE',tar.extractfile(info).read())
        manifest=json.loads((release/'MANIFEST.json').read_text())
        expected_files={path.relative_to(release).as_posix() for path in release.rglob('*')
                        if path.is_file()}-{'MANIFEST.json','SHA256SUMS'}
        self.assertEqual(set(manifest['file_sha256']),expected_files)
        sums={line.split(None,1)[1].lstrip('* ')
              for line in (release/'SHA256SUMS').read_text().splitlines()}
        self.assertEqual(sums,expected_files|{'MANIFEST.json'})
        self.assert_checksums(release)

    def test_git_tag_version_retained_directory_and_no_private_files(self):
        self.git('tag','v1.2.3')
        if os.name == 'posix':
            subprocess.run(['bash', str(self.root/'pack.sh'), 'linux', 'amd64'], cwd=self.base,
                           env=self.env, capture_output=True, text=True, timeout=30, check=True)
        else:
            self.successful('linux','amd64')
        release=self.release('release');self.assertTrue(release.is_dir());self.assertFalse((self.root/'release-v99.88.77-progressive_agent').exists())
        archive=self.archives();self.assertEqual(len(archive),1);self.assertIn('x86_64-unknown-linux-musl',archive[0].name)
        preview='plugins/python-pdf-preview/run.py'
        for name in ['progressive-agent','plugins/webui/webui','scripts/setup_documents.py','plugins/python-deepseek/run.py','plugins/python-documents/run.py','plugins/python-documents/requirements.txt',preview,'LICENSE','THIRD_PARTY_NOTICES.md','README.md','MANIFEST.json','SHA256SUMS','config/example.toml']:
            self.assertTrue((release/name).is_file(),name)
        readme=(release/'README.md').read_text()
        self.assertIn('./progressive-agent --config config/example.toml',readme)
        self.assertIn('ingress-token',readme)
        self.assertIn('WebUI login token:',readme)
        self.assertIn('token file:',readme)
        self.assertIn('L1+L2',readme)
        self.assertIn('快照 v4',readme)
        self.assertNotIn('快照 v3',readme)
        self.assertIn('Office',readme)
        self.assertIn('PA_OFFICE_PREVIEW_HOME',readme)
        for name in ['third_party/licenses','runtime-licenses','RUNTIME_NOTICES.md']:
            self.assertFalse((release/name).exists(),name)
        with tarfile.open(archive[0]) as tar:
            self.assertEqual(tar.extractfile(f'{release.name}/{preview}').read(), (self.root/preview).read_bytes())
            names=tar.getnames();self.assertTrue(all(n==release.name or n.startswith(release.name+'/') for n in names));self.assertTrue(all(not x.issym() and not x.islnk() for x in tar.getmembers()))
            for info in tar.getmembers():
                self.assertNotIn('local.toml',info.name);self.assertNotIn('.progressive-agent',info.name);self.assertNotIn('/tmp/',info.name);self.assertNotIn('/.env',info.name)
                if info.isfile():self.assertNotIn(b'NEVER_PACKAGE',tar.extractfile(info).read())
        manifest=json.loads((release/'MANIFEST.json').read_text())
        self.assertEqual(manifest['file_sha256'][preview],self.sha(self.root/preview))
        self.assertIn('1.2.3',json.dumps(manifest));self.assertNotIn('99.88.77',release.name)
        self.assertIs(manifest['debug'],False)
        self.assertIs(manifest['license_materials']['bundled'],False)
        self.assertEqual(manifest['license_materials']['generator'],'scripts/license_inventory.py')
        self.assertTrue(any('license texts are not bundled' in note for note in manifest['notes']))
        self.assert_checksums(release)
        calls=self.calls();build=next(x for x in calls if 'build' in x)
        for flag in ['--locked','--release','--bins','--target','--workspace']:self.assertIn(flag,build)
        self.assertFalse(any('fetch' in call for call in calls))
        self.assertEqual(sum('metadata' in call for call in calls),1)
        self.assertFalse((self.root/'target/license-inventory').exists())

    def test_debug_pack_uses_debug_profile_and_marks_package(self):
        self.git('tag','v1.2.3');self.successful('linux','x86_64','--debug')
        release=self.release('debug');self.assertTrue(release.is_dir())
        archive=self.archives();self.assertEqual(len(archive),1);self.assertIn('-debug-x86_64-unknown-linux-musl.tar.gz',archive[0].name)
        self.assertIn(b'fixture binary debug progressive-agent',(release/'progressive-agent').read_bytes())
        manifest=json.loads((release/'MANIFEST.json').read_text());self.assertIs(manifest['debug'],True)
        self.assertTrue(any('debug profile' in note for note in manifest['notes']))
        readme=(release/'README.md').read_text();self.assertIn('debug profile',readme);self.assertIn('不要用于发布',readme)
        self.assertFalse((release/'third_party/licenses').exists())
        calls=self.calls();build=next(x for x in calls if 'build' in x)
        self.assertNotIn('--release',build)
        self.assertFalse(any('fetch' in call for call in calls))
        self.assert_checksums(release)

    def test_without_tag_fails_without_cargo_fallback(self):
        result=self.run_pack('linux','x86_64');self.assertNotEqual(result.returncode,0);self.assertIn('tag',(result.stdout+result.stderr).lower());self.assertEqual(self.archives(),[]);self.assertFalse((self.base/'cargo-calls.jsonl').exists())
    def test_existing_directory_never_deleted_or_overwritten(self):
        self.git('tag','v1.2.3');out=self.release('release');out.mkdir();(out/'sentinel').write_text('keep')
        self.assertNotEqual(self.run_pack('linux','x86_64').returncode,0);self.assertEqual((out/'sentinel').read_text(),'keep');self.assertEqual(self.archives(),[])
    def test_repeat_keeps_both_existing_outputs(self):
        self.git('tag','v1.2.3');self.successful('linux','x86_64');archive=self.archives()[0];before=self.sha(archive)
        self.assertNotEqual(self.run_pack('linux','x86_64').returncode,0);self.assertEqual(self.sha(archive),before);self.assertTrue((self.release('release')/'plugins/webui/webui').is_file())
    def test_debug_and_release_names_do_not_collide(self):
        self.git('tag','v1.2.3');self.successful('linux','x86_64');self.successful('linux','x86_64','--debug')
        self.assertEqual(len(self.archives()),2);self.assertTrue((self.release('release')/'progressive-agent').is_file());self.assertTrue((self.release('debug')/'progressive-agent').is_file())
    def test_build_failure_does_not_publish_archive(self):
        self.git('tag','v1.2.3');self.assertNotEqual(self.run_pack('linux','x86_64',FAKE_BUILD_FAIL='1').returncode,0);self.assertEqual(self.archives(),[])
    def test_missing_webui_does_not_publish_archive(self):
        self.git('tag','v1.2.3');self.assertNotEqual(self.run_pack('linux','x86_64',FAKE_MISSING_WEBUI='1').returncode,0);self.assertEqual(self.archives(),[])
    def test_invalid_tag_and_unsupported_target_are_rejected(self):
        self.git('tag','release/not-a-version');self.assertNotEqual(self.run_pack('linux','x86_64').returncode,0)
        self.assertNotEqual(self.run_pack('windows','x86_64').returncode,0);self.assertNotEqual(self.run_pack('linux','mips').returncode,0);self.assertEqual(self.archives(),[])
    def test_tag_without_v_gnu_and_output_parent(self):
        self.git('tag','2.3.4-rc.1');out=self.base/'separate output';self.successful('linux-gnu','x64',PACK_OUT_DIR=str(out))
        self.assertTrue((out/'release-v2.3.4-rc.1-progressive_agent').is_dir());self.assertEqual(len(list(out.glob('*x86_64-unknown-linux-gnu.tar.gz'))),1)
    def test_arm64_alias_only_changes_explicit_target(self):
        self.git('tag','v1.2.3');self.successful('linux-musl','arm64');self.assertEqual(len(list(self.root.glob('*aarch64-unknown-linux-musl.tar.gz'))),1)
    def test_dirty_metadata_does_not_publish_untracked_names(self):
        self.git('tag','v1.2.3');self.write('private-workspace-note-DO_NOT_PUBLISH','private local content')
        self.successful('linux','x86_64');release=self.release('release')
        manifest=json.loads((release/'MANIFEST.json').read_text());self.assertTrue(manifest['dirty']);self.assertGreater(manifest['dirty_entry_count'],0)
        self.assertNotIn('dirty_status',manifest);self.assertNotIn('DO_NOT_PUBLISH',json.dumps(manifest))
    def test_webui_ships_as_independent_native_plugin(self):
        self.git('tag','v1.2.3');self.successful('linux','x86_64');release=self.release('release')
        plugin=release/'plugins/webui/webui'
        self.assertEqual(plugin.stat().st_mode & 0o111,0o111)
        self.assertFalse((release/'webui').exists())
        self.assertFalse((release/'plugins/debug-ui').exists())
        manifest=json.loads((release/'MANIFEST.json').read_text())
        self.assertNotIn('plugins/debug-ui/debug-ui',manifest['file_sha256'])
        readme=(release/'README.md').read_text()
        self.assertIn('无需 Python、venv',readme)
        self.assertNotIn('wheelhouse',readme)
        self.assertNotIn('debug-ui',readme)
        self.assertIn('唯一的预置 UI',readme)
        self.assertIn('缺失时启动/验收必须失败',readme)
        self.assertIn('plugins/webui/webui',(release/'SHA256SUMS').read_text())
        with tarfile.open(self.archives()[0]) as tar:
            self.assertIn(release.name+'/plugins/webui/webui',tar.getnames())

    def test_core_cannot_own_the_webui_binary(self):
        self.git('tag','v1.2.3')
        result=self.run_pack('linux','x86_64',FAKE_CORE_OWNS_PLUGIN='1')
        self.assertNotEqual(result.returncode,0)
        self.assertIn('plugins/webui/Cargo.toml',result.stderr)
        self.assertEqual(self.archives(),[])

    def test_explicit_rc_clean_untagged_builds_from_head_without_cargo_version(self):
        head=self.git('rev-parse','HEAD')
        self.assertEqual(self.git('tag','--list'),'')
        self.successful('linux','x86_64','--rc-version','0.2.0-rc.1')
        release=self.rc_release();self.assertTrue(release.is_dir())
        archive=self.archives();self.assertEqual(len(archive),1)
        self.assertEqual(archive[0].name,'release-v0.2.0-rc.1-progressive_agent-x86_64-unknown-linux-musl.tar.gz')
        manifest=json.loads((release/'MANIFEST.json').read_text())
        self.assertEqual(manifest['release_version'],'v0.2.0-rc.1')
        self.assertEqual(manifest['normalized_version'],'0.2.0-rc.1')
        self.assertEqual(manifest['version_source'],'explicit_rc')
        self.assertEqual(manifest['head_commit'],head)
        self.assertTrue(manifest['head_commit'])
        self.assertIsNone(manifest['git_tag'])
        self.assertIsNone(manifest['tag_commit'])
        self.assertFalse(manifest['head_matches_tag'])
        self.assertFalse(manifest['exact_tag_source'])
        self.assertFalse(manifest['dirty'])
        self.assertEqual(manifest['dirty_entry_count'],0)
        self.assertEqual(manifest['package_directory'],release.name)
        self.assertEqual(manifest['archive'],archive[0].name)
        packaged_readme=(release/'README.md').read_text()
        self.assertIn('0.2.0-rc.1',packaged_readme)
        self.assertIn('非稳定预发布 RC',packaged_readme)
        self.assertIn('显式“发现模型”',packaged_readme)
        self.assertIn('0600 权限的明文托管文件',packaged_readme)
        self.assertIn('未加密',packaged_readme)
        self.assertNotIn('99.88.77',json.dumps(manifest))
        self.assertEqual(self.git('rev-parse','HEAD'),head)
        self.assertEqual(self.git('tag','--list'),'')
        self.assert_checksums(release)
        with tarfile.open(archive[0]) as tar:
            names=tar.getnames()
            self.assertTrue(all(name==release.name or name.startswith(release.name+'/') for name in names))
            self.assertTrue(all(not info.issym() and not info.islnk() for info in tar.getmembers()))
            for info in tar.getmembers():
                self.assertNotIn(b'NEVER_PACKAGE',tar.extractfile(info).read() if info.isfile() else b'')
        self.assert_rc_archive_closed(release,archive[0])

    def test_stable_without_rc_keeps_tag_only_version_source(self):
        self.git('tag','v2.3.4')
        head=self.git('rev-parse','HEAD')
        self.successful('linux','x86_64')
        release=self.root/'release-v2.3.4-progressive_agent'
        self.assertTrue(release.is_dir())
        manifest=json.loads((release/'MANIFEST.json').read_text())
        self.assertEqual(manifest['release_version'],'v2.3.4')
        self.assertEqual(manifest['version_source'],'git_tag')
        self.assertEqual(manifest['git_tag'],'v2.3.4')
        self.assertEqual(manifest['tag_commit'],head)
        self.assertEqual(manifest['head_commit'],head)
        self.assertTrue(manifest['head_matches_tag'])
        self.assertTrue(manifest['exact_tag_source'])
        self.assertNotIn('99.88.77',json.dumps(manifest))
        self.assertEqual(self.git('tag','--list'),'v2.3.4')

    def test_explicit_rc_never_invokes_tag_describe_or_tag_commands(self):
        real_git=shutil.which('git',path=os.defpath)
        self.write_fake('git',f"""import json,os,sys
with open(os.environ['FIXTURE_GIT_CALLS'],'a') as stream:
 stream.write(json.dumps(sys.argv[1:])+'\\n')
os.execv({real_git!r},['git',*sys.argv[1:]])
""")
        log=self.base/'git-calls.jsonl'
        self.successful('linux','x86_64','--rc-version','0.2.0-rc.1',
                        FIXTURE_GIT_CALLS=str(log))
        calls=[json.loads(line) for line in log.read_text().splitlines()]
        self.assertTrue(calls)
        self.assertFalse(any('describe' in call or 'tag' in call for call in calls),calls)

    def test_explicit_rc_rechecks_clean_head_after_build(self):
        result=self.run_pack('linux','x86_64','--rc-version','0.2.0-rc.1',
                             FAKE_DIRTY_DURING_BUILD='1')
        self.assertNotEqual(result.returncode,0,result.stdout+result.stderr)
        self.assertIn('clean',(result.stdout+result.stderr).lower())
        self.assertTrue((self.root/'untracked-build-change').is_file())
        self.assertEqual(self.archives(),[])
        self.assertFalse(self.rc_release().exists())

    def test_explicit_rc_rejects_stable_missing_prerelease_and_malformed_versions(self):
        for version in ['0.2.0','0.2.0+build.7','0.2','release-not-semver','v0.2.0-rc.1',' 0.2.0-rc.1']:
            with self.subTest(version=version):
                result=self.run_pack('linux','x86_64','--rc-version',version)
                self.assertNotEqual(result.returncode,0,result.stdout+result.stderr)
                self.assertIn('rc',(result.stdout+result.stderr).lower())
                self.assertEqual(self.archives(),[])
                self.assertFalse((self.base/'cargo-calls.jsonl').exists())
                self.assertFalse(self.rc_release().exists())

    def test_explicit_rc_rejects_dirty_worktree(self):
        self.write('dirty-local-note-DO_NOT_PACKAGE','private content')
        result=self.run_pack('linux','x86_64','--rc-version','0.2.0-rc.1')
        self.assertNotEqual(result.returncode,0,result.stdout+result.stderr)
        self.assertIn('clean',(result.stdout+result.stderr).lower())
        self.assertEqual(self.archives(),[])
        self.assertFalse((self.base/'cargo-calls.jsonl').exists())
        self.assertFalse(self.rc_release().exists())

    def test_explicit_rc_rejects_missing_head(self):
        shutil.rmtree(self.root/'.git')
        self.git('init','-q')
        result=self.run_pack('linux','x86_64','--rc-version','0.2.0-rc.1')
        self.assertNotEqual(result.returncode,0,result.stdout+result.stderr)
        self.assertIn('head',(result.stdout+result.stderr).lower())
        self.assertEqual(self.archives(),[])
        self.assertFalse((self.base/'cargo-calls.jsonl').exists())
        self.assertFalse(self.rc_release().exists())

    def test_explicit_rc_ignores_reachable_tag_and_never_moves_tags(self):
        self.git('tag','v9.9.9')
        self.successful('linux','x86_64','--rc-version','0.2.0-rc.1')
        release=self.rc_release();self.assertTrue(release.is_dir())
        manifest=json.loads((release/'MANIFEST.json').read_text())
        self.assertEqual(manifest['release_version'],'v0.2.0-rc.1')
        self.assertIsNone(manifest['git_tag'])
        self.assertIsNone(manifest['tag_commit'])
        self.assertEqual(self.git('tag','--list'),'v9.9.9')
        self.assertFalse((self.root/'release-v9.9.9-progressive_agent').exists())

    def test_explicit_rc_no_overwrite_keeps_directory_and_archive(self):
        self.successful('linux','x86_64','--rc-version','0.2.0-rc.1')
        release=self.rc_release();archive=self.archives()[0]
        before=self.sha(archive);calls_before=len(self.calls())
        result=self.run_pack('linux','x86_64','--rc-version','0.2.0-rc.1')
        self.assertNotEqual(result.returncode,0,result.stdout+result.stderr)
        self.assertIn('overwrite',(result.stdout+result.stderr).lower())
        self.assertEqual(self.sha(archive),before)
        self.assertTrue((release/'plugins/webui/webui').is_file())
        self.assertEqual(len(self.archives()),1)
        self.assertEqual(len(self.calls()),calls_before)

if __name__=='__main__':unittest.main(verbosity=2)
