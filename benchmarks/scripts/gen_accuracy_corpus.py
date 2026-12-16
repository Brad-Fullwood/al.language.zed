#!/usr/bin/env python3
"""Build an AL corpus with deliberately planted defects — one project per case.

Isolation matters. An earlier version of this corpus put every case in a single
project, and the three syntax errors aborted compilation before the binder ever
ran, so alc scored 3/13 and looked far weaker than it is. A compiler that stops
at parse errors is behaving correctly; the benchmark was wrong. Each case now
gets its own project so every defect is reached.

Each case names the diagnostics that report its defect: the accepted codes of
each engine with the exact file and line. Any other diagnostic earns nothing,
however close to the defect it is.

Every case holds its own copy of the symbol packages. The native tools do not
read packages through a link that leaves an untrusted project, so a shared
folder behind a link would hide the symbols from them and not from alc.

Cases must contain EXACTLY the planted defect and nothing else. An earlier
revision named every codeunit method `Run`, which collides with the built-in
`Codeunit.Run` and produced AL0440 in all fourteen files — alc reported that
instead of the planted defect and scored 8/14 for the wrong reasons. Methods
are named `Execute` for this reason. Any change here should be re-validated by
confirming the control case compiles clean.
"""
import json
import os
import shutil
import tempfile
from pathlib import Path

from package_staging import stage_package_set

HERE = os.path.dirname(os.path.abspath(__file__))
BENCH = os.path.dirname(HERE)
SRC_PKGS = os.environ.get("AL_BENCH_PACKAGES", "")

ENGINES = ("alc", "al_lsp", "native_build", "native_check")


def at(code, line, file="Case.al"):
    """One diagnostic that reports the planted defect: its code, file and line."""
    return {"code": code, "line": line, "file": file}


def both(code, line):
    """A duplicate involves two declarations, and either one is the right place."""
    return [at(code, line, "Second.al"), at(code, line, "First.al")]


def sites(**by_engine):
    """The accepted diagnostics per engine. An engine left out has no check."""
    unknown = sorted(set(by_engine) - set(ENGINES))
    if unknown:
        raise ValueError(f"unknown engines: {unknown}")
    return {engine: by_engine.get(engine, []) for engine in ENGINES}


# How the accepted diagnostics in `expected` were established:
#   alc           compiling each case with alc 17.0.34, 18.0.43 and 18.1.43.
#                 All three give the same codes and lines.
#   native_build  `al-explorer pack-native --json` at commit 35681a91.
#   native_check  `al-explorer native-check --json` at commit 35681a91. Its
#                 findings name an object and a file and have no line, so the
#                 line is None.
#   al_lsp        the native diagnostics al-lsp publishes at commit 35681a91,
#                 and Microsoft's own diagnostics, which the semantic pass
#                 passes on with the code and line alc gives them.
# A parser reports a missing token where it expected it or at the next token,
# so the engines differ on the line of the first two syntax cases. Each engine
# is held to the exact line it uses.
CASES = [
    # ---- syntactic: any parser should catch these ----
    dict(id="syn_missing_semicolon", cls="syntax", detects="missing ';'",
         files={"Case.al": '''codeunit 50100 "Syn Missing Semi"
{
    procedure Bad()
    var
        X: Integer;
    begin
        X := 1
        X := 2;
    end;
}
'''}, defect_line=7,
         expected=sites(alc=[at("AL0111", 8)],
                       al_lsp=[at("syntax", 7), at("AL0111", 8)],
                       native_build=[at("ALN0001", 7)])),

    dict(id="syn_unclosed_brace", cls="syntax", detects="unbalanced braces / unexpected EOF",
         files={"Case.al": '''codeunit 50101 "Syn Unclosed"
{
    procedure Bad()
    begin
        Message('hi');
    end;
'''}, defect_line=6,
         expected=sites(alc=[at("AL0104", 7)],
                       al_lsp=[at("syntax", 6), at("AL0104", 7)],
                       native_build=[at("ALN0001", 6)])),

    dict(id="syn_bad_property", cls="syntax", detects="invalid property name",
         files={"Case.al": '''table 50102 "Syn Bad Property"
{
    fields
    {
        field(1; "Entry No."; Integer)
        {
            DataClassificationX = CustomerContent;
        }
    }
}
'''}, defect_line=7,
         expected=sites(alc=[at("AL0124", 7)],
                       al_lsp=[at("AL0124", 7)],
                       native_build=[at("ALN2405", 7)])),

    # ---- name resolution: needs a symbol table ----
    dict(id="sem_undeclared_var", cls="binding", detects="undeclared identifier",
         files={"Case.al": '''codeunit 50110 "Sem Undeclared Var"
{
    procedure Execute()
    var
        Known: Integer;
    begin
        Known := 1;
        Unknown := Known + 1;
    end;
}
'''}, defect_line=8,
         expected=sites(alc=[at("AL0118", 8)],
                       al_lsp=[at("AL0118", 8)],
                       native_build=[at("AL0118", 8)])),

    dict(id="sem_unknown_object", cls="binding", detects="unknown object reference",
         files={"Case.al": '''codeunit 50111 "Sem Unknown Object"
{
    procedure Execute()
    var
        Rec: Record "This Table Does Not Exist At All";
    begin
        Rec.Init();
    end;
}
'''}, defect_line=5,
         expected=sites(alc=[at("AL0185", 5)],
                       al_lsp=[at("AL0185", 5)],
                       native_build=[at("AL0185", 5)])),

    dict(id="sem_unknown_field", cls="binding", detects="unknown field on a known record",
         files={"Case.al": '''codeunit 50112 "Sem Unknown Field"
{
    procedure Execute()
    var
        Cust: Record Customer;
    begin
        Cust."No." := '10000';
        Cust."Totally Bogus Field" := 1;
    end;
}
'''}, defect_line=8,
         expected=sites(alc=[at("AL0132", 8)],
                       al_lsp=[at("AL0132", 8)],
                       native_build=[at("AL0132", 8)])),

    dict(id="sem_unknown_method", cls="binding", detects="unknown method on a known record",
         files={"Case.al": '''codeunit 50113 "Sem Unknown Method"
{
    procedure Execute()
    var
        Cust: Record Customer;
    begin
        Cust.NoSuchMethodHere();
    end;
}
'''}, defect_line=7,
         expected=sites(alc=[at("AL0132", 7)],
                       al_lsp=[at("AL0132", 7)],
                       native_build=[at("AL0132", 7)])),

    dict(id="sem_unknown_procedure", cls="binding", detects="call to undefined procedure",
         files={"Case.al": '''codeunit 50114 "Sem Unknown Procedure"
{
    procedure Execute()
    begin
        ThisProcedureWasNeverDefined(42);
    end;
}
'''}, defect_line=5,
         expected=sites(alc=[at("AL0118", 5)],
                       al_lsp=[at("AL0118", 5)],
                       native_build=[at("AL0118", 5)])),

    # ---- type checking: needs expression types ----
    dict(id="typ_assign_mismatch", cls="typecheck", detects="type mismatch in assignment",
         files={"Case.al": '''codeunit 50120 "Typ Assign Mismatch"
{
    procedure Execute()
    var
        N: Integer;
        R: Record Customer;
    begin
        N := R;
    end;
}
'''}, defect_line=8,
         expected=sites(alc=[at("AL0122", 8)],
                       al_lsp=[at("AL0122", 8)],
                       native_build=[at("AL0122", 8)])),

    dict(id="typ_arg_count", cls="typecheck", detects="wrong argument count",
         files={"Case.al": '''codeunit 50121 "Typ Arg Count"
{
    procedure Execute()
    begin
        Helper(1, 2, 3);
    end;

    local procedure Helper(A: Integer)
    begin
        Message(Format(A));
    end;
}
'''}, defect_line=5,
         expected=sites(alc=[at("AL0126", 5)],
                       al_lsp=[at("AL0126", 5)],
                       native_build=[at("AL0126", 5)])),

    dict(id="typ_arg_type", cls="typecheck", detects="wrong argument type",
         files={"Case.al": '''codeunit 50122 "Typ Arg Type"
{
    procedure Execute()
    var
        R: Record Customer;
    begin
        Helper(R);
    end;

    local procedure Helper(A: Integer)
    begin
        Message(Format(A));
    end;
}
'''}, defect_line=7,
         expected=sites(alc=[at("AL0133", 7)],
                       al_lsp=[at("AL0133", 7)],
                       native_build=[at("AL0133", 7)])),

    # Microsoft accepts this program: AL returns the default value on the path
    # without `exit`. It is no fault that alc misses, and alc is not scored on
    # it. The native build warns at the conditional `exit`.
    dict(id="typ_missing_return", cls="typecheck", detects="not all code paths return a value",
         files={"Case.al": '''codeunit 50123 "Typ Missing Return"
{
    procedure Compute(X: Integer): Integer
    begin
        if X > 0 then
            exit(X);
    end;
}
'''}, defect_line=3,
         expected=sites(alc=[], al_lsp=[],
                       native_build=[at("ALN2210", 5)]),
         microsoft_accepts=True),

    # ---- project rules: need whole-workspace knowledge ----
    dict(id="prj_id_out_of_range", cls="project", detects="object ID outside app.json idRanges",
         files={"Case.al": '''codeunit 90000 "Prj Out Of Range"
{
    procedure Execute()
    begin
        Message('id 90000 is outside the declared 50000-69999 range');
    end;
}
'''}, defect_line=1,
         expected=sites(alc=[at("AL0297", 1)],
                       al_lsp=[at("AL0297", 1)],
                       native_build=[at("ALN1003", 1)],
                       native_check=[at("AL-NC002", None)])),

    dict(id="prj_duplicate_id", cls="project", detects="duplicate object ID across files",
         files={
             "First.al": '''codeunit 50140 "Prj Dup First"
{
    procedure Execute()
    begin
        Message('first');
    end;
}
''',
             "Second.al": '''codeunit 50140 "Prj Dup Second"
{
    procedure Execute()
    begin
        Message('second — same ID as First.al');
    end;
}
''',
         }, defect_line=1, defect_file="Second.al",
         expected=sites(alc=both("AL0264", 1),
                       al_lsp=both("AL-NC001", 1) + both("AL0264", 1),
                       native_build=both("ALN1001", 1),
                       native_check=both("AL-NC001", None))),

    # ---- control: reporting anything here is a false positive ----
    dict(id="ok_clean", cls="control", detects="NOTHING — must report zero errors",
         files={"Case.al": '''codeunit 50130 "Ok Clean"
{
    procedure Execute()
    var
        Cust: Record Customer;
        Total: Decimal;
    begin
        Cust.SetLoadFields("Balance (LCY)");
        if Cust.FindSet() then
            repeat
                Total += Cust."Balance (LCY)";
            until Cust.Next() = 0;
        Message(Format(Total));
    end;
}
'''}, defect_line=None, expected=sites()),
]


def app_json(idx, name):
    return {
        "id": f"d0000000-0000-0000-0000-0000000001{idx:02d}",
        "name": f"AL Bench Accuracy {name}",
        "publisher": "Bench",
        "version": "1.0.0.0",
        "platform": "28.0.0.0",
        "application": "28.0.0.0",
        "runtime": "17.0",
        "idRanges": [{"from": 50000, "to": 69999}],
    }


def main():
    projects_root = Path(BENCH, "projects").resolve()
    root = projects_root / "accuracy"
    if root.parent != projects_root or root == Path(root.anchor) or root == Path.home().resolve():
        raise RuntimeError(f"refusing unsafe accuracy corpus path: {root}")

    package_source = Path(SRC_PKGS).expanduser().resolve() if SRC_PKGS else None
    if package_source is not None and package_source.is_relative_to(root):
        raise RuntimeError(
            f"AL_BENCH_PACKAGES is inside {root}, which this script replaces"
        )

    projects_root.mkdir(parents=True, exist_ok=True)
    staging = Path(tempfile.mkdtemp(prefix=".accuracy-stage-", dir=projects_root))

    manifest = []
    for i, c in enumerate(CASES):
        project_name = "case_" + c["id"]
        proj = staging / project_name
        final_proj = root / project_name
        src = proj / "src"
        src.mkdir(parents=True)
        with open(proj / "app.json", "w") as fh:
            json.dump(app_json(i, c["id"]), fh, indent=2)
        stage_package_set(proj, package_source)
        for fn, body in c["files"].items():
            with open(src / fn, "w") as fh:
                fh.write(body)
        manifest.append({
            "id": c["id"], "class": c["cls"], "expect": c["detects"],
            "project": str(final_proj),
            "files": sorted(c["files"]),
            "defect_file": c.get("defect_file", sorted(c["files"])[0]),
            "defect_line": c["defect_line"],
            "expected": c["expected"],
            "microsoft_accepts": c.get("microsoft_accepts", False),
        })

    with open(staging / "manifest.json", "w") as fh:
        json.dump(manifest, fh, indent=2)

    if root.is_symlink():
        root.unlink()
    elif root.is_dir():
        shutil.rmtree(root)
    elif root.exists():
        raise RuntimeError(f"expected accuracy corpus path to be a directory: {root}")
    staging.replace(root)

    print(f"wrote {len(CASES)} isolated case projects to {root}")
    for m in manifest:
        print(f"  {m['class']:<10} {m['id']:<24} line {m['defect_line']}  {m['expect']}")


if __name__ == "__main__":
    main()
