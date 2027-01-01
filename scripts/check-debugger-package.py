"""Check the debugger's install directory without building the native workspace."""

import json
import subprocess
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PACKAGE = ROOT / "extensions" / "al-debugger"


def read_toml(path):
    with path.open("rb") as source:
        return tomllib.load(source)


def check():
    if not __debug__:
        raise SystemExit("Run without -O to enable package checks")
    manifest = read_toml(PACKAGE / "extension.toml")
    full = read_toml(ROOT / "extension.toml")
    adapter = manifest["id"]
    assert adapter == "al-debugger" and adapter not in full["debug_adapters"]
    assert manifest["debug_adapters"] == {adapter: {}}
    assert set(manifest) == {
        "id", "name", "version", "authors", "description", "repository",
        "schema_version", "lib", "debug_adapters", "capabilities",
    }, "Only register the debugger in the companion"
    # Zed also discovers resources on disk even when the manifest omits them.
    for name in ("languages", "grammars", "themes", "icon_themes", "snippets"):
        assert not (PACKAGE / name).exists(), f"Unexpected companion resource: {name}"
    assert (PACKAGE / "LICENSE").read_bytes() == (ROOT / "LICENSE").read_bytes()
    assert manifest["repository"] == full["repository"]
    assert manifest["capabilities"] == [{
        "kind": "download_file",
        "host": "github.com",
        "path": full["repository"].removeprefix("https://github.com/").split("/")
        + ["releases", "download", "*", "*"],
    }]

    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--offline"],
        cwd=PACKAGE,
    ))
    local = [p for p in metadata["packages"] if p["source"] is None]
    assert len(local) == 1 and local[0]["name"] == "zed-al-debugger"
    assert local[0]["version"] == manifest["version"]
    assert Path(metadata["workspace_root"]) == PACKAGE
    assert any(t["kind"] == ["cdylib"] and Path(t["src_path"]).resolve() == ROOT / "src/lib.rs"
               for t in local[0]["targets"])
    api = [p["version"] for p in metadata["packages"] if p["name"] == "zed_extension_api"]
    assert api == [manifest["lib"]["version"]]

    schema = json.loads((PACKAGE / "debug_adapter_schemas" / f"{adapter}.json").read_text())
    assert schema["properties"]["adapter"]["const"] == adapter
    example = (PACKAGE / "README.md").read_text().split("```json\n")[1].split("```")[0]
    replay, = json.loads(example)
    assert replay["adapter"] == adapter and replay["request"] == "launch"
    assert replay["snapshotFileName"].strip() and "snapshot" not in replay
    print(f"OK: isolated {adapter} {manifest['version']}, API {api[0]}, replay configuration")


if __name__ == "__main__":
    check()
