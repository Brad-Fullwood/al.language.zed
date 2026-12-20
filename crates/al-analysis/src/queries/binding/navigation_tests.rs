//! All native navigation queries should agree about a call's declaration.

use al_workspace::Workspace;
use url::Url;

use crate::queries::{
    code_lens::{code_lens, CodeLensKind},
    definition::definition,
    hover::hover_native,
    references::references,
    rename::{prepare_rename, prepare_rename_checked, rename, RenameError},
    Position,
};

fn open(ws: &Workspace, name: &str, source: &str) -> Url {
    let uri = Url::from_file_path(std::env::temp_dir().join(format!("{name}.al"))).unwrap();
    ws.documents.open(uri.clone(), source.to_owned()).unwrap();
    ws.file_index
        .add_file(uri.to_file_path().unwrap(), source.to_owned());
    uri
}

fn at(source: &str, needle: &str) -> Position {
    let (before, _) = source.split_once(needle).unwrap();
    Position {
        line: before.matches('\n').count() as u32,
        character: before.rsplit('\n').next().unwrap().encode_utf16().count() as u32,
    }
}

fn counts(ws: &Workspace, uri: &Url) -> Vec<usize> {
    code_lens(ws, uri)
        .unwrap()
        .into_iter()
        .filter_map(|lens| match lens.kind {
            CodeLensKind::Reference(n) => Some(n),
            _ => None,
        })
        .collect()
}

fn assert_call(
    ws: &Workspace,
    (owner, declaration): (&Url, Position),
    (caller, site): (&Url, Position),
    signature: &str,
) {
    let locations = definition(ws, caller, site)
        .unwrap()
        .expect("call resolves");
    assert_eq!(locations.len(), 1);
    assert_eq!(
        (&locations[0].uri, locations[0].range.start),
        (owner, declaration)
    );
    let hover = hover_native(ws, caller, site)
        .unwrap()
        .expect("call has a hover");
    assert!(
        hover.contents.contains(signature),
        "{signature}: {}",
        hover.contents
    );

    for (uri, from) in [(owner, declaration), (caller, site)] {
        let uses = references(ws, uri, from, false).unwrap();
        assert_eq!(uses.len(), 1, "{uses:?}");
        assert_eq!((&uses[0].uri, uses[0].range.start), (caller, site));
        let change = rename(ws, uri, from, "SendNow").unwrap().expect("rename");
        let edits: Vec<_> = change
            .changes
            .iter()
            .flat_map(|(file, edits)| edits.iter().map(move |edit| (file, edit.range.start)))
            .collect();
        assert_eq!(edits.len(), 2, "{edits:?}");
        assert!(edits.contains(&(owner, declaration)), "{edits:?}");
        assert!(edits.contains(&(caller, site)), "{edits:?}");
    }
}

#[test]
fn overloads_follow_the_argument_count_in_either_order() {
    let signatures = [
        "PostEntry()",
        "PostEntry(N: Integer)",
        "PostEntry(N: Integer; M: Integer)",
    ];
    let calls = [
        "PostEntry(/* no arguments, here */);",
        "PostEntry /* one */ (StrLen(CopyStr('a,b', 1)));",
        "PostEntry( /* two */ StrLen('x,y'), 2);",
    ];
    for local in [false, true] {
        for reverse_declarations in [false, true] {
            for reverse_calls in [false, true] {
                let ws = Workspace::new();
                let mut declarations =
                    signatures.map(|signature| format!("procedure {signature} begin end;"));
                let mut statements =
                    calls.map(|call| format!("{}{call}", if local { "" } else { "P." }));
                if reverse_declarations {
                    declarations.reverse();
                }
                if reverse_calls {
                    statements.reverse();
                }
                let mut source =
                    format!("codeunit 50100 Posting\n{{\n{}\n", declarations.join("\n"));
                let body = format!(
                    "procedure DoWork()\nvar P: Codeunit Posting;\nbegin\n{}\nend;\n",
                    statements.join("\n")
                );
                if local {
                    source.push_str(&body);
                }
                source.push('}');
                let owner = open(&ws, "Posting", &source);
                let other = format!("codeunit 50101 Caller\n{{\n{body}}}");
                let (caller, text) = if local {
                    (owner.clone(), source.as_str())
                } else {
                    (open(&ws, "Caller", &other), other.as_str())
                };
                assert_eq!(&counts(&ws, &owner)[..3], &[1, 1, 1], "{source}\n{text}");
                for (signature, call) in signatures.iter().zip(calls) {
                    assert_call(
                        &ws,
                        (&owner, at(&source, signature)),
                        (&caller, at(text, call)),
                        signature,
                    );
                }
            }
        }
    }
}

#[test]
fn escaped_member_keeps_its_last_quote_at_every_caret_position() {
    let ws = Workspace::new();
    let name = r#""Say ""Yes""""#;
    let source = format!("codeunit 50100 Special {{ procedure {name}() begin end; }}");
    let usage = format!("codeunit 50101 Caller {{ procedure Invoke() var Q: Codeunit Special; begin /* 🍎 */ Q.{name}(); end; }}");
    let owner = open(&ws, "Special", &source);
    let caller = open(&ws, "Caller", &usage);
    let declaration = at(&source, name);
    let site = at(&usage, name);
    assert_eq!(counts(&ws, &owner), [1]);
    assert_call(
        &ws,
        (&owner, declaration),
        (&caller, site),
        r#"Say "Yes"()"#,
    );
    for offset in 0..name.len() as u32 {
        let pos = Position {
            character: site.character + offset,
            ..site
        };
        let loc = &definition(&ws, &caller, pos).unwrap().unwrap()[0];
        assert_eq!((&loc.uri, loc.range.start), (&owner, declaration));
        let (range, placeholder) = prepare_rename(&ws, &caller, pos).unwrap();
        assert_eq!(placeholder, r#"Say "Yes""#);
        assert_eq!(range.start, site);
        assert_eq!(range.end.character, site.character + name.len() as u32);
        assert_eq!(
            hover_native(&ws, &caller, pos).unwrap().unwrap().range,
            Some(range)
        );
        assert_eq!(references(&ws, &caller, pos, true).unwrap().len(), 2);
        let edits = rename(&ws, &caller, pos, "SendNow").unwrap().unwrap();
        assert_eq!(edits.changes.len(), 2);
        for (_, edits) in edits.changes {
            assert_eq!(edits.len(), 1);
            assert_eq!(edits[0].new_text, r#""SendNow""#);
        }
    }
}

#[test]
fn rename_never_leaves_a_call_bound_to_a_different_overload() {
    let ws = Workspace::new();
    let source = "codeunit 50100 Posting {
        procedure PostEntry(N: Integer) begin end;
        procedure PostEntry(D: Decimal) begin end;
    }";
    let owner = open(&ws, "Posting", source);
    let usage = "codeunit 50101 Caller {
        procedure Invoke() var P: Codeunit Posting;
        begin P.PostEntry(1); end;
    }";
    open(&ws, "Caller", usage);
    for signature in ["PostEntry(N", "PostEntry(D"] {
        let decl = at(source, signature);
        let err = rename(&ws, &owner, decl, "SendNow").unwrap_err();
        let reason = err.to_string();
        assert!(matches!(err, RenameError::UnresolvedCall { line: 3, .. }));
        assert!(
            reason.contains("PostEntry") && reason.contains("Caller.al:3"),
            "{reason}"
        );
        assert_eq!(
            prepare_rename_checked(&ws, &owner, decl)
                .unwrap_err()
                .to_string(),
            reason
        );
    }
    assert!(counts(&ws, &owner).is_empty());
}

#[test]
fn incomplete_and_equally_sized_overloads_do_not_pick_a_declaration() {
    let source = "codeunit 50100 Posting { procedure PostEntry() begin end;\nprocedure PostEntry(N: Integer) begin end;\nprocedure PostEntry(S: Text) begin end;\nprocedure PostEntry(X: Integer; Y: Integer) begin end; }";
    for call in [
        "PostEntry(1);",
        "PostEntry(",
        "PostEntry(1,",
        "PostEntry(;",
        "PostEntry(1;",
        "PostEntry(1, );",
        "PostEntry(1, 2;",
        "PostEntry(1, 2, 3);",
    ] {
        let ws = Workspace::new();
        let owner = open(&ws, "Posting", source);
        let text = format!("codeunit 50101 Caller {{ procedure Invoke() var P: Codeunit Posting; begin P.{call} end; }}");
        let caller = open(&ws, "Caller", &text);
        let site = at(&text, call);
        assert_eq!(counts(&ws, &owner), [0, 0], "{call}");
        assert!(definition(&ws, &caller, site).unwrap().is_none(), "{call}");
        assert!(
            hover_native(&ws, &caller, site).unwrap().is_none(),
            "{call}"
        );
        assert!(prepare_rename(&ws, &caller, site).is_none(), "{call}");
        assert!(
            rename(&ws, &caller, site, "SendNow").unwrap().is_none(),
            "{call}"
        );
        assert!(
            references(&ws, &caller, site, true).unwrap().is_empty(),
            "{call}"
        );
        for signature in ["PostEntry()", "PostEntry(N", "PostEntry(S", "PostEntry(X"] {
            let decl = at(source, signature);
            assert!(
                references(&ws, &owner, decl, false).unwrap().is_empty(),
                "{call}"
            );
            let change = rename(&ws, &owner, decl, "SendNow");
            if call == "PostEntry(1);" && matches!(signature, "PostEntry()" | "PostEntry(X") {
                let change = change.unwrap().unwrap();
                assert_eq!(change.changes.len(), 1, "{call}");
                assert_eq!(change.changes[0].0, owner);
            } else {
                assert!(
                    matches!(change, Err(RenameError::UnresolvedCall { .. })),
                    "{call} {signature}: {change:?}"
                );
            }
        }
    }
}

#[test]
fn a_call_from_another_overload_uses_the_called_signature() {
    let source = "codeunit 50100 Posting {
    local procedure PostEntry(N: Integer) begin PostEntry; end;
    local procedure PostEntry() begin PostEntry(1); end;
}";
    let ws = Workspace::new();
    let uri = open(&ws, "Posting", source);
    assert_eq!(counts(&ws, &uri), [1, 1]);
    for (signature, call) in [
        ("PostEntry()", "PostEntry;"),
        ("PostEntry(N: Integer)", "PostEntry(1)"),
    ] {
        assert_call(
            &ws,
            (&uri, at(source, signature)),
            (&uri, at(source, call)),
            signature,
        );
    }
}

#[test]
fn a_comment_next_to_the_dot_keeps_same_named_members_on_their_own_objects() {
    let ws = Workspace::new();
    let owner = open(
        &ws,
        "Owners",
        "codeunit 50100 First { procedure PostEntry() begin end; }
codeunit 50101 Second { procedure PostEntry() begin end; }",
    );
    let usage = "codeunit 50102 Caller { procedure Invoke() var P: Codeunit First; Q: Codeunit Second; begin
    P /* a */ . /* b */ PostEntry();
    Q /* a */ . /* b */ PostEntry();
end; }";
    let caller = open(&ws, "Caller", usage);
    assert_eq!(counts(&ws, &owner), [1, 1]);
    for line in [0, 1] {
        let args = references(
            &ws,
            &caller,
            Position {
                line: line + 1,
                character: 25,
            },
            true,
        )
        .unwrap();
        assert_eq!(args.len(), 2);
        assert!(args
            .iter()
            .any(|loc| loc.uri == owner && loc.range.start.line == line));
    }
}

#[test]
fn a_name_collision_still_counts_when_the_member_is_overloaded() {
    let ws = Workspace::new();
    open(
        &ws,
        "Item",
        "table 50100 Item {
            procedure PostEntry() begin end;
            procedure PostEntry(N: Integer) begin end;
        }",
    );
    let source = "codeunit 50101 Caller {
        trigger OnRun()
        var Counter: Integer; Entry: Record Item;
        begin
            with Entry do Counter := 1;
        end;
    }";
    let uri = open(&ws, "Caller", source);
    let error = rename(&ws, &uri, at(source, "Counter:"), "PostEntry").unwrap_err();
    assert!(error.to_string().contains("a member of 'Entry'"), "{error}");
}

#[test]
fn a_bare_call_with_two_viable_signatures_stays_unbound() {
    let ws = Workspace::new();
    let source = "codeunit 50100 Posting {
        local procedure PostEntry(N: Integer) begin end;
        local procedure PostEntry(N: Integer; M: Integer := 0) begin end;
        procedure Invoke() begin PostEntry(1); PostEntry(1, 2); end;
    }";
    let uri = open(&ws, "Posting", source);
    let site = at(source, "PostEntry(1);");
    assert_eq!(counts(&ws, &uri), [1, 0]);
    assert!(definition(&ws, &uri, site).unwrap().is_none());
    assert!(hover_native(&ws, &uri, site).unwrap().is_none());
    assert!(references(&ws, &uri, site, true).unwrap().is_empty());
    assert!(prepare_rename(&ws, &uri, site).is_none());
    assert!(rename(&ws, &uri, site, "SendNow").unwrap().is_none());
    for needle in [
        "PostEntry(N: Integer)",
        "PostEntry(N: Integer;",
        "PostEntry(1, 2)",
    ] {
        let start = at(source, needle);
        assert!(
            matches!(
                rename(&ws, &uri, start, "SendNow"),
                Err(RenameError::UnresolvedCall { .. })
            ),
            "{needle}"
        );
        assert!(
            matches!(
                prepare_rename_checked(&ws, &uri, start),
                Err(RenameError::UnresolvedCall { .. })
            ),
            "{needle}"
        );
    }
}

#[test]
fn an_incomplete_call_blocks_rename_only_on_its_receiver() {
    for broken in ["PostEntry(;", "PostEntry(1,", "PostEntry("] {
        let ws = Workspace::new();
        let owner_text = "codeunit 50100 Posting {
            procedure PostEntry() begin end;
            procedure PostEntry(N: Integer) begin end;
        }";
        let owner = open(&ws, "Posting", owner_text);
        let other_text = owner_text.replace("50100 Posting", "50102 Other");
        let other = open(&ws, "Other", &other_text);
        let usage = format!(
            "codeunit 50101 Caller {{
            procedure Invoke() var P: Codeunit Posting; Q: Codeunit Other;
            begin P.PostEntry(1); Q.PostEntry(2); end;
            procedure Editing() var P: Codeunit Posting; begin P.{broken} end;
        }}"
        );
        let caller = open(&ws, "Caller", &usage);
        for (uri, pos) in [
            (&owner, at(owner_text, "PostEntry(N")),
            (&caller, at(&usage, "PostEntry(1)")),
        ] {
            let result = rename(&ws, uri, pos, "SendNow");
            assert!(
                matches!(result, Err(RenameError::UnresolvedCall { line: 4, .. })),
                "{broken}: {result:?}"
            );
        }
        assert_call(
            &ws,
            (&other, at(&other_text, "PostEntry(N")),
            (&caller, at(&usage, "PostEntry(2)")),
            "PostEntry(N: Integer)",
        );
    }
}
