#!/usr/bin/env python3
"""Accuracy comparison: which planted defects does each toolchain actually report?

Every case is its own project (see gen_accuracy_corpus.py), so a parse error in
one case cannot suppress semantic analysis in another.

Only the exact engine, code, file and line specified by the case earn credit.
Report warnings separately from rejected builds. A diagnostic on a clean
control invalidates the comparison. Measure initial and settled LSP results.

Sides:
  alc          — Microsoft's compiler; the engine behind VS Code / Cursor.
  al-lsp       — this repo's server, via textDocument/publishDiagnostics.
  native-build — this repo's production `pack-native` verification gate.
  native-check — this repo's .NET-free workspace checks.
"""
import datetime as dt
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

HERE = os.path.dirname(os.path.abspath(__file__))
BENCH = os.path.dirname(HERE)
REPO = os.path.dirname(BENCH)
sys.path.insert(0, HERE)
from package_staging import PACKAGE_NAMES, package_problems, sha256_file

ALC = os.environ.get("ALC_PATH") or os.path.join(
    os.environ.get("AL_MS_EXT", ""), "bin", "linux", "alc.dll")
EXPLORER = os.path.join(REPO, "target", "release", "al-explorer")
AL_LSP = os.path.join(REPO, "target", "release", "al-lsp")
ROOT = os.path.join(BENCH, "projects", "accuracy")
RESULT_PATH = Path(os.environ.get(
    "AL_BENCH_ACCURACY_RESULT",
    os.path.join(BENCH, "results", "accuracy.json"),
))

QUIET_SECONDS = 1.0

ALC_DIAG = re.compile(r"^(?P<file>.+?)\((?P<line>\d+),(?P<col>\d+)\):\s+"
                      r"(?P<sev>error|warning|info)\s+(?P<code>[A-Za-z0-9]+):\s+(?P<msg>.*)$")


def run_alc(proj):
    out_app = os.path.join(proj, "out.app")
    if os.path.exists(out_app):
        os.remove(out_app)
    t0 = time.perf_counter()
    try:
        p = subprocess.run(
            ["dotnet", ALC, f"/project:{proj}", f"/out:{out_app}",
             f"/packagecachepath:{proj}/.alpackages"],
            capture_output=True, text=True, timeout=600)
        rc, blob, timed_out = p.returncode, p.stdout + "\n" + p.stderr, False
    except subprocess.TimeoutExpired:
        rc, blob, timed_out = -9, "TIMEOUT", True
    ms = (time.perf_counter() - t0) * 1000.0
    diags = []
    for line in blob.splitlines():
        m = ALC_DIAG.match(line.strip())
        if m:
            diags.append({"file": os.path.basename(m.group("file")),
                          "line": int(m.group("line")),
                          "severity": m.group("sev"), "code": m.group("code"),
                          "message": m.group("msg")})
    return {
        "ms": round(ms, 1),
        "rc": rc,
        "diagnostics": diags,
        "raw_tail": blob[-1200:],
        "timed_out": timed_out,
    }


def run_native_check(proj):
    t0 = time.perf_counter()
    try:
        p = subprocess.run([EXPLORER, "native-check", "--json"], cwd=proj,
                           capture_output=True, text=True, timeout=300)
    except subprocess.TimeoutExpired:
        return {
            "ms": 0,
            "rc": -9,
            "diagnostics": [],
            "raw_tail": "TIMEOUT",
            "timed_out": True,
            "parse_error": None,
        }
    ms = (time.perf_counter() - t0) * 1000.0
    diags = []
    parse_error = None
    try:
        data = json.loads(p.stdout)
        items = data if isinstance(data, list) else (
            data.get("findings") or data.get("diagnostics") or data.get("issues") or [])
        for d in items or []:
            if not isinstance(d, dict):
                continue
            diags.append({"file": os.path.basename(d.get("file") or d.get("path") or ""),
                          "line": int(d.get("line") or 0),
                          "severity": d.get("severity", "error"),
                          "code": d.get("code", ""), "message": d.get("message", "")})
    except (json.JSONDecodeError, TypeError, ValueError) as error:
        parse_error = str(error)
    return {"ms": round(ms, 1), "rc": p.returncode, "diagnostics": diags,
            "raw_tail": (p.stdout + p.stderr)[-1200:], "timed_out": False,
            "parse_error": parse_error}


def run_native_build(proj):
    """Run the exact native verifier used by pack-native/normal native builds."""
    out_app = os.path.join(proj, "native-bench.app")
    if os.path.exists(out_app):
        os.remove(out_app)
    t0 = time.perf_counter()
    try:
        p = subprocess.run(
            [EXPLORER, "pack-native", "--project", proj, "--out", out_app, "--json"],
            capture_output=True, text=True, timeout=300)
    except subprocess.TimeoutExpired:
        return {
            "ms": 0,
            "rc": -9,
            "diagnostics": [],
            "raw_tail": "TIMEOUT",
            "timed_out": True,
            "parse_error": None,
        }
    ms = (time.perf_counter() - t0) * 1000.0
    diags = []
    parse_error = None
    try:
        data = json.loads(p.stdout)
        for d in data.get("diagnostics", []) if isinstance(data, dict) else []:
            if not isinstance(d, dict):
                continue
            diags.append({"file": os.path.basename(d.get("file") or ""),
                          "line": int(d.get("line") or 0),
                          "severity": d.get("severity", "error"),
                          "code": d.get("code", ""), "message": d.get("message", "")})
    except (json.JSONDecodeError, TypeError, ValueError) as error:
        parse_error = str(error)
    return {"ms": round(ms, 1), "rc": p.returncode, "diagnostics": diags,
            "raw_tail": (p.stdout + p.stderr)[-1200:], "timed_out": False,
            "parse_error": parse_error}


def publications(events, wanted, start):
    """LSP publications replace the previous set for that URI, even when empty."""
    first, last = {}, {}
    for msg, timestamp in events:
        params = msg.get("params", {})
        uri = params.get("uri")
        if (timestamp >= start and msg.get("method") == "textDocument/publishDiagnostics"
                and uri in wanted and params.get("version") in (None, 1)):
            last[uri] = timestamp, params["diagnostics"]
            first.setdefault(uri, last[uri])
    return first, last


def compiler_completion(events):
    """The server ends work-done progress just before publishing project diagnostics."""
    for msg, timestamp in reversed(events):
        if msg.get("method") != "$/progress":
            continue
        params = msg["params"]
        if str(params["token"]).startswith("al-project-analysis-"):
            value = params["value"]
            if value["kind"] == "end":
                return timestamp, value.get("message", "")
            return None, ""
    return None, ""


def flatten(batch, wanted):
    return [
        {"file": wanted[uri], "line": d["range"]["start"]["line"] + 1,
         "severity": {1: "error", 2: "warning", 3: "info", 4: "hint"}.get(
             d.get("severity", 1), "error"),
         "code": str(d.get("code", "")), "message": d.get("message", "")}
        for uri, (_, items) in batch.items() for d in items
    ]


def run_al_lsp(proj, files, timeout=90.0):
    from lsp_bench import LspClient, path_to_uri
    log = str(RESULT_PATH.parent / "accuracy_al_lsp.stderr.log")
    cli = LspClient([AL_LSP], cwd=proj, stderr_path=log)
    root_uri = path_to_uri(proj)
    init = {"processId": os.getpid(), "rootPath": proj, "rootUri": root_uri,
            "workspaceFolders": [{"uri": root_uri, "name": os.path.basename(proj)}],
            "capabilities": {"workspace": {"workspaceFolders": True, "configuration": True},
                             "textDocument": {"synchronization": {"didSave": True},
                                              "publishDiagnostics": {"relatedInformation": True}},
                             "window": {"workDoneProgress": True}},
            "initializationOptions": {"al": {"codeAnalyzers": []}}}
    r, _ = cli.request("initialize", init, timeout=60)
    if r is None or "error" in r:
        cli.close()
        return {"diagnostics": [], "error": "initialize failed", "missing_files": files}
    cli.notify("initialized", {})
    want = {path_to_uri(os.path.join(proj, "src", fn)): fn for fn in files}
    start = time.perf_counter()
    try:
        for uri, fn in want.items():
            cli.notify("textDocument/didOpen", {"textDocument": {
                "uri": uri, "languageId": "al", "version": 1,
                "text": Path(proj, "src", fn).read_text(encoding="utf-8")}})
        # publishDiagnostics has no final flag. Require a full quiet interval
        # after all files have reported, with an absolute upper bound.
        with cli._event:
            while True:
                first, last = publications(cli._notifications, want, start)
                now = time.perf_counter()
                latest = max((ts for ts, _ in last.values()), default=start)
                ended, message = compiler_completion(cli._notifications)
                complete = len(last) == len(want) and ended is not None
                quiet = max(ended or start, latest) + QUIET_SECONDS - now
                error = None
                if not cli._alive:
                    error = "server disconnected before diagnostics settled"
                elif ended and ("failed" in message or "not available" in message):
                    error = message
                elif complete and quiet <= 0:
                    break
                elif now >= start + timeout:
                    error = "diagnostics did not settle before timeout"
                if error:
                    break
                cli._event.wait(min(start + timeout - now, quiet if complete else timeout))
        return {
            "first_diagnostics": flatten(first, want),
            "diagnostics": flatten(last, want),
            "first_ms": round((min(ts for ts, _ in first.values()) - start) * 1000, 1) if first else None,
            "last_publication_ms": round((latest - start) * 1000, 1) if last else None,
            "compiler_ms": round((ended - start) * 1000, 1) if ended else None,
            "settled_ms": round((now - start) * 1000, 1) if not error else None,
            "error": error,
            "missing_files": sorted(want[u] for u in want.keys() - last.keys()),
        }
    finally:
        cli.close()


def judge(case, diags, tool, rc=None):
    reported = [d for d in diags if d["severity"] in ("error", "warning")]
    control = case["class"] == "control"
    sites = [] if control else case["expected"][tool]
    on = [d for d in reported if {"code": d["code"], "file": d["file"],
                                  "line": d["line"] or None} in sites]
    relevant = reported if control else on
    severities = sorted({d["severity"] for d in relevant})
    return {"caught": (not reported and rc in (None, 0)) if control else bool(on),
            "on_target": len(on), "off_target": len(reported) - len(on),
            "warning_only": bool(on) and severities == ["warning"],
            "rejected": rc == 1 if tool in ("alc", "native_build") else None,
            "severities": severities, "codes": sorted({d["code"] for d in relevant}),
            "messages": [d["message"][:120] for d in relevant[:3]]}


def command_output(args, default="unknown"):
    try:
        result = subprocess.run(args, capture_output=True, text=True, timeout=30)
        text = (result.stdout + result.stderr).strip()
        return text or default
    except (OSError, subprocess.TimeoutExpired):
        return default


def repository_metadata():
    commit = command_output(["git", "-C", REPO, "rev-parse", "HEAD"]).splitlines()[0]
    status = command_output(["git", "-C", REPO, "status", "--porcelain"], "")
    diff = subprocess.run(
        ["git", "-C", REPO, "diff", "--binary", "HEAD"],
        capture_output=True,
        check=True,
    ).stdout
    dirty = bool(status)
    if dirty and os.environ.get("AL_BENCH_ALLOW_DIRTY") != "1":
        raise RuntimeError(
            "publishable benchmarks require a clean repository; "
            "set AL_BENCH_ALLOW_DIRTY=1 only for an explicitly provisional run"
        )
    return {
        "commit": commit,
        "dirty": dirty,
        "trackedDiffSha256": hashlib.sha256(diff).hexdigest() if dirty else None,
    }


def machine_metadata():
    cpu = "unknown"
    try:
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            if line.startswith("model name"):
                cpu = line.split(":", 1)[1].strip()
                break
    except OSError:
        pass
    return {
        "os": platform.platform(),
        "kernel": platform.release(),
        "architecture": platform.machine(),
        "cpu": cpu,
        "logicalCpus": os.cpu_count(),
    }


def compiler_metadata():
    if not shutil.which("dotnet"):
        raise RuntimeError("dotnet is not on PATH")
    if not os.path.isfile(ALC):
        raise RuntimeError(f"alc.dll not found at {ALC}")
    version_output = command_output(["dotnet", ALC, "/?"])
    version = next(
        (line.strip() for line in version_output.splitlines() if "AL Compiler version" in line),
        "unknown",
    )
    if version == "unknown":
        raise RuntimeError("dotnet could not load the Microsoft AL compiler")
    binaries = {}
    for name, path in (("alc", ALC), ("alExplorer", EXPLORER), ("alLsp", AL_LSP)):
        if not os.path.isfile(path) or (name != "alc" and not os.access(path, os.X_OK)):
            raise RuntimeError(f"required release binary is missing: {path}")
        binaries[name] = {"sha256": sha256_file(Path(path))}
    return {"version": version, "binaries": binaries}


def package_metadata(project):
    return [
        {
            "name": path.name,
            "bytes": path.stat().st_size,
            "sha256": sha256_file(Path(path)),
        }
        for path in sorted((Path(project) / ".alpackages").glob("*.app"))
    ]


def published_manifest(manifest):
    sanitized = []
    for case in manifest:
        item = dict(case)
        item["project"] = str(Path(case["project"]).resolve().relative_to(Path(REPO).resolve()))
        sanitized.append(item)
    return sanitized


def sanitize_published_value(value):
    """Remove checkout-specific absolute paths from a machine-readable report."""
    if isinstance(value, dict):
        return {key: sanitize_published_value(item) for key, item in value.items()}
    if isinstance(value, list):
        return [sanitize_published_value(item) for item in value]
    if isinstance(value, str):
        return value.replace(str(Path(REPO).resolve()), "<repo>")
    return value


def write_result(manifest, out):
    RESULT_PATH.parent.mkdir(parents=True, exist_ok=True)
    payload = sanitize_published_value({"manifest": published_manifest(manifest), **out})
    RESULT_PATH.write_text(json.dumps(payload, indent=2) + "\n")


def prepare_result_directory():
    """Create every output parent needed before the first benchmark process starts."""
    RESULT_PATH.parent.mkdir(parents=True, exist_ok=True)


def main():
    prepare_result_directory()
    out = {
        "schemaVersion": 3,
        "generatedAtUtc": dt.datetime.now(dt.timezone.utc).isoformat(),
        "repository": repository_metadata(),
        "machine": machine_metadata(),
        "quietSeconds": QUIET_SECONDS,
        "codeAnalyzers": [],
        "valid": False,
        "cases": {},
    }
    tools = ("alc", "al_lsp", "native_build", "native_check")
    execution_errors = []
    unavailable = []
    try:
        manifest = json.loads(Path(ROOT, "manifest.json").read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        manifest = []
        unavailable.append(str(exc))
    if not any(case.get("class") == "control" for case in manifest):
        unavailable.append("accuracy manifest has no clean control case")
    if not any(case.get("class") != "control" for case in manifest):
        unavailable.append("accuracy manifest has no planted defects")
    for case in manifest:
        project = Path(case["project"])
        problems = package_problems(project)
        if not problems:
            packages = package_metadata(project)
            if len(packages) != len(PACKAGE_NAMES) or packages != out.setdefault("packageSet", packages):
                problems.append("package set differs from the pinned case inputs")
        unavailable.extend(f"{case['id']}: {problem}" for problem in problems)
        if "expected" not in case:
            unavailable.append(f"{case['id']}: regenerate the outdated manifest")
    try:
        out["compiler"] = compiler_metadata()
    except (OSError, RuntimeError) as exc:
        unavailable.append(str(exc))
    if unavailable:
        out["unavailableInputs"] = unavailable
        write_result(manifest, out)
        print(f"UNAVAILABLE: {unavailable[0]}", file=sys.stderr)
        return 2

    for m in manifest:
        proj = m["project"]
        print(f"\n### {m['id']}  ({m['class']})")
        res = {}
        a = run_alc(proj)
        if a["rc"] not in (0, 1) or a["timed_out"] or (a["rc"] and not a["diagnostics"]):
            execution_errors.append(
                f"{m['id']}: alc execution was not scoreable (rc={a['rc']}, timeout={a['timed_out']})"
            )
        res["alc"] = {"raw": a, "score": judge(m, a["diagnostics"], "alc", a.get("rc"))}
        print(f"  alc          rc={a['rc']:<4} diags={len(a['diagnostics']):<3} "
              f"{a['ms']:>7.0f} ms  caught={res['alc']['score']['caught']}")
        l = run_al_lsp(proj, m["files"])
        if l.get("error"):
            execution_errors.append(f"{m['id']}: al-lsp {l['error']}")
        res["al_lsp"] = {"raw": l, "score": judge(m, l["diagnostics"], "al_lsp", l.get("rc"))}
        res["al_lsp"]["first_score"] = judge(m, l.get("first_diagnostics", []), "al_lsp")
        print(f"  al-lsp       diags={len(l['diagnostics']):<3} "
              f"caught={res['al_lsp']['score']['caught']}")
        b = run_native_build(proj)
        if b["rc"] not in (0, 1) or b["timed_out"] or b["parse_error"] or (b["rc"] and not b["diagnostics"]):
            execution_errors.append(
                f"{m['id']}: native build execution was not scoreable "
                f"(rc={b['rc']}, timeout={b['timed_out']}, parse={b['parse_error']})"
            )
        res["native_build"] = {"raw": b, "score": judge(m, b["diagnostics"], "native_build", b.get("rc"))}
        print(f"  native-build rc={b['rc']:<4} diags={len(b['diagnostics']):<3} "
              f"{b['ms']:>7.0f} ms  caught={res['native_build']['score']['caught']}")
        try:
            n = run_native_check(proj)
        finally:
            # Each generated case owns a separate workspace daemon. Leaving
            # those running changes the load for the cases that follow.
            subprocess.run([EXPLORER, "daemon-shutdown"], cwd=proj,
                           capture_output=True, timeout=30, check=False)
        # `native-check` deliberately exits non-zero when it reports
        # build-blocking findings. A non-zero status is scoreable when the
        # JSON contract parsed and contains diagnostics, just like
        # `pack-native`; only a silent non-zero exit is an execution failure.
        if n["rc"] not in (0, 1) or n["timed_out"] or n["parse_error"] or (
            n["rc"] != 0 and not n["diagnostics"]
        ):
            execution_errors.append(
                f"{m['id']}: native-check execution was not scoreable "
                f"(rc={n['rc']}, timeout={n['timed_out']}, parse={n['parse_error']})"
            )
        res["native_check"] = {"raw": n, "score": judge(m, n["diagnostics"], "native_check", n.get("rc"))}
        print(f"  native-check rc={n['rc']:<4} diags={len(n['diagnostics']):<3} "
              f"{n['ms']:>7.0f} ms  caught={res['native_check']['score']['caught']}")
        out["cases"][m["id"]] = {"class": m["class"], "expect": m["expect"], "tools": res}
        write_result(manifest, out)

    print("\n=== per-case ===")
    print(f"{'case':<26}{'class':<11}{'alc':<7}{'al-lsp':<9}{'nbld':<7}{'nchk':<7}{'ours':<7}")
    for m in manifest:
        c = out["cases"][m["id"]]["tools"]
        def mk(t):
            return "OK" if c[t]["score"]["caught"] else "--"
        ours = "OK" if (c["al_lsp"]["score"]["caught"] or
                        c["native_build"]["score"]["caught"] or
                        c["native_check"]["score"]["caught"]) else "--"
        if m["class"] == "control":
            ours = "OK" if (c["al_lsp"]["score"]["caught"] and
                            c["native_build"]["score"]["caught"] and
                            c["native_check"]["score"]["caught"]) else "--"
        print(f"{m['id']:<26}{m['class']:<11}{mk('alc'):<7}{mk('al_lsp'):<9}"
              f"{mk('native_build'):<7}{mk('native_check'):<7}{ours:<7}")

    real = [m for m in manifest if m["class"] != "control"]
    ctrl = [m for m in manifest if m["class"] == "control"]
    print(f"\n=== totals (of {len(real)} real defects) ===")
    totals = {}
    for t in tools:
        n = sum(1 for m in real if out["cases"][m["id"]]["tools"][t]["score"]["caught"])
        fp = any(not out["cases"][m["id"]]["tools"][t]["score"]["caught"] for m in ctrl)
        scores = [out["cases"][m["id"]]["tools"][t]["score"] for m in real]
        totals[t] = {"caught": n, "total": len(real), "false_positive": fp,
                     "warning_only": sum(score["warning_only"] for score in scores),
                     "rejected": (sum(score["rejected"] for score in scores)
                                  if t in ("alc", "native_build") else None)}
        if t == "al_lsp":
            totals[t]["first_caught"] = sum(
                out["cases"][m["id"]]["tools"][t]["first_score"]["caught"] for m in real)
            totals[t]["first_false_positive"] = any(
                not out["cases"][m["id"]]["tools"][t]["first_score"]["caught"] for m in ctrl)
        counts = totals[t]
        print(f"  {t:<14} {n}/{len(real)}  warnings only={counts['warning_only']}"
              + (f"  rejected={counts['rejected']}" if counts["rejected"] is not None else "")
              + (f"  first={counts['first_caught']}/{len(real)}" if t == "al_lsp" else ""))
    ours_n = sum(1 for m in real
                 if out["cases"][m["id"]]["tools"]["al_lsp"]["score"]["caught"]
                 or out["cases"][m["id"]]["tools"]["native_build"]["score"]["caught"]
                 or out["cases"][m["id"]]["tools"]["native_check"]["score"]["caught"])
    totals["ours_combined"] = {"caught": ours_n, "total": len(real)}
    print(f"  {'ours (any)':<14} {ours_n}/{len(real)}")

    by_class = {}
    for m in real:
        cl = m["class"]
        d = by_class.setdefault(cl, {t: 0 for t in tools} | {"n": 0, "ours": 0})
        d["n"] += 1
        for t in tools:
            if out["cases"][m["id"]]["tools"][t]["score"]["caught"]:
                d[t] += 1
        if (out["cases"][m["id"]]["tools"]["al_lsp"]["score"]["caught"]
                or out["cases"][m["id"]]["tools"]["native_build"]["score"]["caught"]
                or out["cases"][m["id"]]["tools"]["native_check"]["score"]["caught"]):
            d["ours"] += 1
    print("\n=== by class ===")
    print(f"{'class':<12}{'n':<4}{'alc':<7}{'ours':<7}")
    for cl, d in by_class.items():
        print(f"{cl:<12}{d['n']:<4}{d['alc']:<7}{d['ours']:<7}")

    out["totals"] = totals
    out["by_class"] = by_class
    controls = [t for t in tools if totals[t]["false_positive"]
                or totals[t].get("first_false_positive")]
    out["failedControls"] = controls
    out["valid"] = not execution_errors and not controls
    out["executionErrors"] = execution_errors
    write_result(manifest, out)
    print(f"\nwrote {RESULT_PATH}")
    if not out["valid"]:
        for tool in controls:
            print(f"INVALID: {tool} failed the clean control", file=sys.stderr)
        for error in execution_errors:
            print(f"INVALID: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
