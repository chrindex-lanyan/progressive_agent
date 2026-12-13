# Desktop runtime staging

`desktop/scripts/stage-runtime.sh` fills this directory before a Tauri build.
Release binaries and the generated manifest are ignored by git.

Expected layout:

```text
runtime/
    progressive-agent
    plugins/webui/webui
    runtime-manifest.json
    LICENSE
    THIRD_PARTY_NOTICES.md
```

`runtime-manifest.json` lists the two executables and their SHA-256 digests.
The shell verifies every listed file before starting Core and copies the
manifest-listed files to a private per-version directory when the bundled
files are not executable.

Do not hand-edit the manifest; rerun the staging script after rebuilding Core
or WebUI.
