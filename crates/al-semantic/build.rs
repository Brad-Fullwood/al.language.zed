use std::path::PathBuf;
use std::process::Command;

fn main() {
    if std::env::var_os("CARGO_FEATURE_SEMANTIC").is_some() {
        let rid = nethost_rid();
        build_semantic_bridge(rid);
        link_nethost(rid);
    }
}

/// The version of the `Microsoft.NETCore.App.Host.<rid>` NuGet package whose
/// `libnethost` the semantic build links. AlBridge.csproj downloads the same
/// version. Changing it means recording the hashes below again.
const NETHOST_VERSION: &str = "8.0.33";

/// The `contentHash` that NuGet writes to `.nupkg.metadata` for each runtime
/// pack of `NETHOST_VERSION` from nuget.org (SHA-512, base64, the package
/// content without its signature). NuGet checks the package signature and
/// this hash when it downloads the package.
const NETHOST_CONTENT_HASHES: &[(&str, &str)] = &[
    (
        "linux-x64",
        "cokAVP7BzNgEp4LO+0NIJXfZYzCweWvjsqQMe/HFfVlEgUgeTRxTCzKPCPpbMIJbyhGMNAFboQsE82rfewCV2w==",
    ),
    (
        "linux-arm64",
        "W5qI+GjuwfLaf2vOeQaSFP369xuAEUS5a+GeZZ9pDfJz+XbeSCCG7cxDrvlWZdL3yBD8NlMqtNIoSm7+Pv/bSQ==",
    ),
    (
        "linux-musl-x64",
        "mjY6pn85KOYxRSannEaXrQrAAF4jovnrApjBsIt7iZSoC8azW+LbJ4ZVT1WX7Zd6FalA+HPrzu8u/noQ0jDfhw==",
    ),
    (
        "linux-musl-arm64",
        "ZLV078i1rsHdNePoNASiJYlUmOZ1qNU5DkLc/0rjpcy97goHkXvPSF9bYr/zXptS9W0L/zRCfxXqpM49d7+8sw==",
    ),
    (
        "osx-x64",
        "9vjP9of3bQqKyHoEExBznhjVfISOcwsNSp1TVhzi8V2hy5hKFkFK0w6ujIiuYeppMcLNHByiBxmMPtmtqHUnMA==",
    ),
    (
        "osx-arm64",
        "VZXb/AWyHtyPgk8NdCzGmiQwAEWjEcK5df0q+BO0hzJYXzDnM8Q0qlfQbaPBS75443Tyt4h5rkVgVVWzvLXKxw==",
    ),
    (
        "win-x64",
        "e556aVZdDtAVRDSjawtDFVdxp5WuPajX5WnhA4frXSRd2iTwQQ1lsvWAxMQV1yMI/Xp5SZJcqFYfdXaSnt7C3g==",
    ),
    (
        "win-arm64",
        "OVp4rIKTsSe9WUOVGeJFNsA1BEgm2qjs2/Yw8ZQie4n8S7zCY5ZTknlATzbbRETDLbeqGFi3wZaDSynlOYSXmg==",
    ),
    (
        "win-x86",
        "yYZSq2ipBhMVL7LyKRs0N0EzxiNch3xvKpImrOGyzSAyFqQBmz9WLmpRkLkmBfOW5G7ruecHnHHHQ1mtzwVfSw==",
    ),
];

/// The .NET runtime identifier of the cargo target.
fn nethost_rid() -> &'static str {
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    match (os.as_str(), arch.as_str(), env.as_str()) {
        ("linux", "x86_64", "musl") => "linux-musl-x64",
        ("linux", "aarch64", "musl") => "linux-musl-arm64",
        ("linux", "x86_64", _) => "linux-x64",
        ("linux", "aarch64", _) => "linux-arm64",
        ("macos", "x86_64", _) => "osx-x64",
        ("macos", "aarch64", _) => "osx-arm64",
        ("windows", "x86_64", _) => "win-x64",
        ("windows", "aarch64", _) => "win-arm64",
        ("windows", "x86", _) => "win-x86",
        _ => panic!(
            "the `semantic` feature has no .NET host library for target {os}-{arch}-{env}. \
             Set AL_NETHOST_DIR to a folder that holds libnethost for this target, or build \
             without `--features semantic`."
        ),
    }
}

/// Copy `libnethost` into OUT_DIR and link it from there.
///
/// The library comes from AL_NETHOST_DIR when that is set, for example the
/// runtime pack of an installed SDK:
/// `<dotnet root>/packs/Microsoft.NETCore.App.Host.<rid>/<version>/runtimes/<rid>/native`.
/// Otherwise it comes from the pinned NuGet package in the global packages
/// folder (NUGET_PACKAGES, or `.nuget/packages` in the home folder), which the
/// bridge build restores, and the package must carry the recorded hash.
/// netcorehost's own download picks the highest version listed on nuget.org,
/// a preview build included, and needs the network on every clean build.
fn link_nethost(rid: &str) {
    println!("cargo:rerun-if-env-changed=AL_NETHOST_DIR");
    println!("cargo:rerun-if-env-changed=NUGET_PACKAGES");
    let file = if rid.starts_with("win-") {
        "libnethost.lib"
    } else {
        "libnethost.a"
    };
    let source = match std::env::var_os("AL_NETHOST_DIR") {
        Some(dir) => {
            let library = PathBuf::from(dir).join(file);
            assert!(
                library.is_file(),
                "AL_NETHOST_DIR is set, but {} does not exist. Point it at the folder of {file} \
                 for {rid}, for example <dotnet root>/packs/Microsoft.NETCore.App.Host.{rid}/\
                 <version>/runtimes/{rid}/native.",
                library.display()
            );
            println!(
                "cargo:warning=Linking {} from AL_NETHOST_DIR, which has no recorded hash",
                library.display()
            );
            library
        }
        None => pinned_nethost(rid, file),
    };
    println!("cargo:rerun-if-changed={}", source.display());
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("nethost");
    std::fs::create_dir_all(&out_dir).expect("create the nethost output folder");
    std::fs::copy(&source, out_dir.join(file)).expect("copy libnethost into OUT_DIR");
    println!("cargo:rustc-link-search=native={}", out_dir.display());
    if rid.starts_with("win-") {
        println!("cargo:rustc-link-lib=static=libnethost");
        println!("cargo:rustc-link-lib=dylib=advapi32");
    } else {
        println!("cargo:rustc-link-lib=static=nethost");
        if rid.starts_with("osx-") {
            println!("cargo:rustc-link-lib=dylib=c++");
        } else {
            println!("cargo:rustc-link-lib=dylib=stdc++");
        }
    }
}

/// The `libnethost` of the pinned package, after checking its recorded hash.
fn pinned_nethost(rid: &str, file: &str) -> PathBuf {
    let expected = NETHOST_CONTENT_HASHES
        .iter()
        .find(|(known, _)| *known == rid)
        .map(|(_, hash)| *hash)
        .unwrap_or_else(|| {
            panic!(
                "no hash is recorded for Microsoft.NETCore.App.Host.{rid} {NETHOST_VERSION}. \
                 Set AL_NETHOST_DIR to the folder of {file} for {rid}."
            )
        });
    let packages = nuget_packages_folder();
    let package = packages
        .join(format!("microsoft.netcore.app.host.{rid}"))
        .join(NETHOST_VERSION);
    let library = package.join("runtimes").join(rid).join("native").join(file);
    let restore = format!(
        "Restore it once with network access: dotnet restore crates/al-semantic/bridge/AlBridge.csproj \
         -p:AlNethostRid={rid}. Or set AL_NETHOST_DIR to the folder of {file} in an installed \
         SDK: <dotnet root>/packs/Microsoft.NETCore.App.Host.{rid}/<version>/runtimes/{rid}/native."
    );
    assert!(
        library.is_file(),
        "the `semantic` feature links {file} from the NuGet package \
         Microsoft.NETCore.App.Host.{rid} {NETHOST_VERSION}, which is not in {}. {restore}",
        packages.display()
    );
    let metadata = package.join(".nupkg.metadata");
    let recorded = std::fs::read_to_string(&metadata).unwrap_or_default();
    assert!(
        recorded.contains(&format!("\"contentHash\": \"{expected}\"")),
        "{} does not carry the recorded content hash {expected} of \
         Microsoft.NETCore.App.Host.{rid} {NETHOST_VERSION}. Delete {} and restore it again. {restore}",
        metadata.display(),
        package.display()
    );
    println!("cargo:rerun-if-changed={}", metadata.display());
    library
}

/// NuGet's global packages folder: NUGET_PACKAGES, or `.nuget/packages` in
/// the home folder.
fn nuget_packages_folder() -> PathBuf {
    if let Some(folder) = std::env::var_os("NUGET_PACKAGES") {
        return PathBuf::from(folder);
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .expect("HOME or USERPROFILE is set, or NUGET_PACKAGES names the NuGet packages folder");
    PathBuf::from(home).join(".nuget").join("packages")
}

/// Compile the C# semantic bridge DLL via `dotnet build`.
///
/// The bridge DLL is placed in OUT_DIR/bridge/. A debug build finds it there
/// at runtime through the OUT_DIR path baked in at compile time. A release
/// build does not keep that path (see `build_output_dir` in src/host.rs) and
/// finds the bridge in bridge/ beside the executable or in AL_BRIDGE_DIR, so a
/// release build run from a checkout needs AL_BRIDGE_DIR set to that folder:
/// target/release/build/al-semantic-<hash>/out/bridge, or
/// target/release/build/al-semantic/<hash>/out/bridge with the build folder
/// layout of newer cargo.
fn build_semantic_bridge(rid: &str) {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let bridge_dir = manifest_dir.join("bridge");
    let csproj = bridge_dir.join("AlBridge.csproj");

    assert!(
        csproj.is_file(),
        "bridge project not found at {}",
        csproj.display()
    );

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let output_dir = out_dir.join("bridge");
    let project = std::fs::read_to_string(&csproj).expect("read the bridge project");
    assert!(
        project.contains(&format!(">{NETHOST_VERSION}</AlNethostVersion>")),
        "AlBridge.csproj and build.rs name different versions of the .NET host package"
    );

    println!("cargo:rerun-if-env-changed=AL_BRIDGE_PREBUILT");

    // If a prebuilt bridge directory is provided (e.g. cross-compilation, where
    // `dotnet` is unavailable inside the build container), copy it into OUT_DIR
    // instead of invoking `dotnet build`. The bridge is platform-agnostic IL,
    // so a host-built copy works for any target.
    if let Ok(prebuilt) = std::env::var("AL_BRIDGE_PREBUILT") {
        let prebuilt_dir = PathBuf::from(&prebuilt);
        let dll = prebuilt_dir.join("AlBridge.dll");
        let runtime_config = prebuilt_dir.join("AlBridge.runtimeconfig.json");
        assert!(
            dll.is_file() && runtime_config.is_file(),
            "AL_BRIDGE_PREBUILT must contain AlBridge.dll and AlBridge.runtimeconfig.json"
        );
        std::fs::create_dir_all(&output_dir).expect("create semantic bridge output directory");
        for entry in std::fs::read_dir(&prebuilt_dir).expect("read AL_BRIDGE_PREBUILT") {
            let from = entry.expect("read AL_BRIDGE_PREBUILT entry").path();
            if from.is_file() {
                if let Some(name) = from.file_name() {
                    std::fs::copy(&from, output_dir.join(name))
                        .expect("copy prebuilt semantic bridge artifact");
                }
            }
        }
        println!(
            "cargo:warning=Bridge DLL copied from AL_BRIDGE_PREBUILT={}",
            prebuilt
        );
        println!("cargo:rerun-if-changed=bridge/Bridge.cs");
        println!("cargo:rerun-if-changed=bridge/AlBridge.csproj");
        return;
    }

    // The restore of the bridge also downloads the pinned host package that
    // `link_nethost` links, unless AL_NETHOST_DIR names another library.
    let mut command = Command::new("dotnet");
    command
        .args(["build", "-c", "Release", "--nologo", "-v", "q", "-o"])
        .arg(&output_dir)
        .arg(&csproj);
    if std::env::var_os("AL_NETHOST_DIR").is_none() {
        command
            .arg(format!("-p:AlNethostRid={rid}"))
            .arg(format!("-p:AlNethostVersion={NETHOST_VERSION}"));
    }
    let status = command.status();

    match status {
        Ok(s) if s.success() => {
            assert!(
                output_dir.join("AlBridge.dll").is_file()
                    && output_dir.join("AlBridge.runtimeconfig.json").is_file(),
                "dotnet build succeeded but did not produce the required bridge artifacts"
            );
            println!(
                "cargo:warning=Bridge DLL compiled to {}",
                output_dir.display()
            );
        }
        Ok(s) => panic!(
            "dotnet build exited with {s} while compiling {}. Without network access the \
             restore needs Microsoft.NETCore.App.Host.{rid} {NETHOST_VERSION} in the NuGet \
             packages folder, or AL_NETHOST_DIR set to the folder of libnethost in an \
             installed SDK.",
            csproj.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => panic!(
            "the `semantic` feature needs the .NET 8 SDK to build the AL bridge, \
             but `dotnet` was not found on PATH.\n\
             Install it from https://dotnet.microsoft.com/download/dotnet/8.0, or \
             point AL_BRIDGE_PREBUILT at a directory containing a prebuilt \
             AlBridge.dll + AlBridge.runtimeconfig.json.\n\
             Building without `--features semantic` links the no-op stub host instead."
        ),
        Err(e) => panic!("failed to run dotnet build: {e}"),
    }

    println!("cargo:rerun-if-changed=bridge/Bridge.cs");
    println!("cargo:rerun-if-changed=bridge/AlBridge.csproj");
}
