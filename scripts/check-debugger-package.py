"""Check the isolated debugger package or bundle its prebuilt release component."""

import argparse
import json
import subprocess
import tomllib
from pathlib import Path
from zipfile import ZipFile, ZipInfo

ROOT = Path(__file__).resolve().parents[1]
PACKAGE = ROOT / "extensions" / "al-debugger"


def read_toml(path):
    with path.open("rb") as source:
        return tomllib.load(source)


def check_sources():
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

    schema = json.loads((PACKAGE / "debug_adapter_schemas" / f"{adapter}.json").read_text())
    assert schema["properties"]["adapter"]["const"] == adapter
    example = (PACKAGE / "README.md").read_text().split("```json\n")[1].split("```")[0]
    replay, = json.loads(example)
    assert replay["adapter"] == adapter and replay["request"] == "launch"
    assert replay["snapshotFileName"].strip() and "snapshot" not in replay
    version = manifest["version"]
    assert version == full["version"], "Companion and full extension versions differ"
    assert version == read_toml(PACKAGE / "Cargo.toml")["package"]["version"], "Stale companion Cargo.toml"
    lock = read_toml(PACKAGE / "Cargo.lock")["package"]
    assert [p["version"] for p in lock if p["name"] == "zed-al-debugger"] == [version], "Stale companion Cargo.lock"
    assert manifest["lib"] == {"kind": "Rust", "version": next(
        p["version"] for p in lock if p["name"] == "zed_extension_api"
    )}, "Companion API mismatch"
    return manifest


def check_metadata(manifest):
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

    print(f"OK: isolated {manifest['id']} {manifest['version']}, API {api[0]}, replay configuration")


def bundle(manifest, wasm, output, tag):
    version = manifest["version"]
    # src/lib.rs release_tag strips build metadata before fetching native assets.
    if "+" in version or tag != f"v{version}":
        raise SystemExit(f"Expected native release v{version} without build metadata, got {tag}")
    if wasm.name != "zed_al_debugger.wasm":
        raise SystemExit("Expected the companion artifact zed_al_debugger.wasm")
    subprocess.run(["bash", ROOT / "scripts/check-zed-wasm-component.sh", wasm], check=True)
    component = wasm.read_bytes()
    commit = subprocess.check_output(
        ["git", "rev-parse", "--short=12", "HEAD"], cwd=ROOT, text=True,
    ).strip()
    stamp = f"{version}+git.{commit}".encode()
    # Rust string literals may be adjacent in the component's data section.
    if stamp not in component or stamp + b".dirty" in component:
        raise SystemExit(f"Expected clean companion build {stamp.decode()}")

    # ZipFile.write inherits timestamps and permissions from the checkout.
    # Use fixed metadata and only the runtime files plus the MIT licence.
    schema = "debug_adapter_schemas/al-debugger.json"
    files = {
        "extension.toml": (PACKAGE / "extension.toml").read_bytes(),
        "extension.wasm": component,
        schema: (PACKAGE / schema).read_bytes(),
        "LICENSE": (PACKAGE / "LICENSE").read_bytes(),
    }
    with ZipFile(output, "w") as archive:
        for name, data in files.items():
            entry = ZipInfo(name)
            entry.create_system = 3
            entry.external_attr = 0o100644 << 16
            archive.writestr(entry, data)
    print(f"OK: {output} for {tag}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bundle", nargs=2, metavar=("WASM", "ZIP"))
    parser.add_argument("--tag", help="Require the release tag to match the native download")
    args = parser.parse_args()
    manifest = check_sources()
    if args.bundle:
        wasm, output = args.bundle
        tag = args.tag if args.tag is not None else f"v{manifest['version']}"
        bundle(manifest, Path(wasm), Path(output), tag)
    else:
        check_metadata(manifest)
