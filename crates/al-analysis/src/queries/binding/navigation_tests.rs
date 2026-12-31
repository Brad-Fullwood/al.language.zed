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

#[test]
fn qualified_and_escaped_receivers_keep_their_own_overloads() {
    for (owner_name, receiver, subtype, decoy) in [
        ("Posting", "P", "Sample.Tools.Posting", "Posting"),
        ("Posting", r#""Escaped ""P""""#, "Posting", "Other"),
        (
            r#""Post. ""A""""#,
            "P",
            r#"Sample.Tools."Post. ""A""""#,
            "Other",
        ),
        (r#""Post. ""A""""#, "P", r#""Post. ""A""""#, "Other"),
    ] {
        let ws = Workspace::new();
        let methods = "procedure PostEntry() begin end; procedure PostEntry(N: Integer) begin end;";
        let source =
            format!("namespace Sample.Tools;\ncodeunit 50100 {owner_name} {{ {methods} }}");
        let owner = open(&ws, "Owner", &source);
        let other = open(
            &ws,
            "Other",
            &format!("namespace Decoy.Tools;\ncodeunit 50102 {decoy} {{ {methods} }}"),
        );
        let usage = format!(
            "codeunit 50101 Caller {{
            procedure Invoke() var {receiver}: Codeunit {subtype};
            begin {receiver}.PostEntry(1); end;
        }}"
        );
        let caller = open(&ws, "Caller", &usage);
        assert_eq!(counts(&ws, &owner), [0, 1], "{usage}");
        assert_eq!(counts(&ws, &other), [0, 0], "{usage}");
        assert_call(
            &ws,
            (&owner, at(&source, "PostEntry(N")),
            (&caller, at(&usage, "PostEntry(1)")),
            "PostEntry(N: Integer)",
        );
    }
}

#[test]
fn parameterless_expression_calls_bind_and_count_without_parentheses() {
    for receiver in ["P.", ""] {
        let ws = Workspace::new();
        let declarations = "procedure Amount(): Integer begin exit(1); end;
            procedure Amount(N: Integer): Integer begin exit(N); end;";
        let body = format!(
            "procedure Invoke() var P: Codeunit Posting; N: Integer;
            begin
                N := {receiver}Amount;
                N := {receiver}Amount + 1;
                Message('%1', {receiver}Amount);
                if {receiver}Amount > 0 then N := 1;
                N := {receiver}Amount(3);
            end;"
        );
        let local = receiver.is_empty();
        let source = format!(
            "codeunit 50100 Posting {{ {declarations} {} }}",
            if local { body.as_str() } else { "" }
        );
        let owner = open(&ws, "Owner", &source);
        let usage = format!("codeunit 50101 Caller {{ {body} }}");
        let (caller, text) = if local {
            (owner.clone(), source.as_str())
        } else {
            (open(&ws, "Caller", &usage), usage.as_str())
        };
        let zero = at(&source, "Amount()");
        let one = at(&source, "Amount(N");
        assert_eq!(&counts(&ws, &owner)[..2], &[4, 1], "{text}");
        assert_call(
            &ws,
            (&owner, one),
            (&caller, at(text, "Amount(3)")),
            "Amount(N: Integer)",
        );
        for needle in ["Amount;", "Amount +", "Amount);", "Amount >"] {
            let site = at(text, needle);
            let locs = definition(&ws, &caller, site).unwrap().unwrap();
            assert_eq!((&locs[0].uri, locs[0].range.start), (&owner, zero));
            assert!(hover_native(&ws, &caller, site)
                .unwrap()
                .unwrap()
                .contents
                .contains("Amount()"));
            assert_eq!(references(&ws, &caller, site, false).unwrap().len(), 4);
            let edits = rename(&ws, &caller, site, "TotalAmount").unwrap().unwrap();
            assert_eq!(
                edits
                    .changes
                    .iter()
                    .map(|(_, edits)| edits.len())
                    .sum::<usize>(),
                5
            );
        }
    }
}

#[test]
fn a_call_from_another_object_skips_local_overloads_of_the_same_size() {
    let ws = Workspace::new();
    let source = "codeunit 50100 Hash
{
    local procedure CalcHash(Media: Record Customer): Integer begin end;
    local procedure CalcHash(Stream: InStream; Length: Integer): Integer begin end;
    internal procedure CalcHash(Data: Text): Integer begin end;
}";
    let owner = open(&ws, "Hash", source);
    let text = "codeunit 50101 Caller
{
    procedure Run()
    var H: Codeunit Hash;
    begin
        H.CalcHash('https://example.com');
    end;
}";
    let caller = open(&ws, "Caller", text);
    // Caller cannot reach the local overloads, so only the Text one fits.
    assert_eq!(counts(&ws, &owner), [0, 0, 1]);
    assert_call(
        &ws,
        (&owner, at(source, "CalcHash(Data")),
        (&caller, at(text, "CalcHash('")),
        "CalcHash(Data: Text)",
    );

    // A call inside Hash can still reach both one-parameter overloads, so
    // the zero on the Record overload is uncertain and hidden. The outside
    // call stays bound to the Text overload.
    let ws = Workspace::new();
    let source = source.replace(
        "internal procedure CalcHash(Data: Text): Integer begin end;",
        "internal procedure CalcHash(Data: Text): Integer begin end;\n    procedure Own(C: Record Customer) begin CalcHash(C); end;",
    );
    let owner = open(&ws, "Hash", &source);
    let caller = open(&ws, "Caller", text);
    assert_eq!(counts(&ws, &owner), [0, 1, 0]);
    let found = definition(&ws, &caller, at(text, "CalcHash('")).unwrap();
    assert_eq!(found.unwrap()[0].range.start, at(&source, "CalcHash(Data"));
}

/// The loader turns package Option fields into pseudo-enums named after the
/// field. Inside a table, `"Account Type"::"Bank Account"` names the table's
/// own field, which has no such type, so the pseudo-enum must not take it.
#[test]
fn a_field_qualifier_binds_to_the_field_before_a_pseudo_enum_of_its_name() {
    use crate::resolution::test_support::enum_entry;
    let ws = Workspace::new();
    let mut pseudo = enum_entry(
        -1,
        "Account Type",
        vec![al_symbols::EnumValueSymbol {
            is_obsolete: false,
            ordinal: 0,
            name: "Bank Account".to_string(),
        }],
    );
    pseudo.synthetic = true;
    ws.symbols.add_entries(&[pseudo]);
    open(
        &ws,
        "AccountType",
        "enum 50100 \"Gen. Journal Account Type\" { value(0; Customer) { } value(1; \"Bank Account\") { } }",
    );
    let source = "table 50100 \"Deposit Line\"
{
    fields
    {
        field(3; \"Account Type\"; Enum \"Gen. Journal Account Type\") { }
    }
    procedure Show()
    begin
        if \"Account Type\" = \"Account Type\"::Customer then
            exit;
        case \"Account Type\" of
            \"Account Type\"::\"Bank Account\":
                exit;
        end;
    end;
}";
    let uri = open(&ws, "DepositLine", source);
    let declaration = at(source, "\"Account Type\";");
    let qualifier = at(source, "\"Account Type\"::\"Bank");
    let found = definition(&ws, &uri, qualifier)
        .unwrap()
        .expect("qualifier binds");
    assert_eq!(found.len(), 1);
    assert_eq!((&found[0].uri, found[0].range.start), (&uri, declaration));
    let inside_header = Position {
        character: declaration.character + 3,
        ..declaration
    };
    let found = definition(&ws, &uri, inside_header)
        .unwrap()
        .expect("header binds");
    assert_eq!(found.len(), 1);
    assert_eq!((&found[0].uri, found[0].range.start), (&uri, declaration));
    let mut expected: Vec<_> = source
        .match_indices("\"Account Type\"")
        .map(|(index, _)| at(source, &source[index..]))
        .collect();
    expected.sort_by_key(|p| (p.line, p.character));
    for from in [declaration, qualifier] {
        let mut uses: Vec<_> = references(&ws, &uri, from, true)
            .unwrap()
            .into_iter()
            .map(|location| location.range.start)
            .collect();
        uses.sort_by_key(|p| (p.line, p.character));
        assert_eq!(uses, expected, "from {from:?}");
    }
}

#[test]
fn an_enum_extension_value_header_binds_to_the_value_before_a_page_of_its_name() {
    let ws = Workspace::new();
    let base = open(
        &ws,
        "TemplateType",
        "enum 50100 \"Template Type\"
{
    Extensible = true;
    value(0; General) { }
}",
    );
    let page = open(
        &ws,
        "BankDepositsPage",
        "page 50102 \"Bank Deposits\"
{
}",
    );
    let extension_source = "enumextension 50101 \"Template Type Ext\" extends \"Template Type\"
{
    value(15; \"Bank Deposits\")
    {
    }
}";
    let extension = open(&ws, "TemplateTypeExt", extension_source);
    let user_source = "codeunit 50103 Setup
{
    procedure Run()
    var
        T: Enum \"Template Type\";
    begin
        T := \"Template Type\"::\"Bank Deposits\";
        Page.Run(Page::\"Bank Deposits\");
    end;
}";
    let user = open(&ws, "Setup", user_source);
    let _ = (&base, &page);
    let header = at(extension_source, "\"Bank Deposits\")");
    let inside_header = Position {
        character: header.character + 3,
        ..header
    };
    let found = definition(&ws, &extension, inside_header)
        .unwrap()
        .expect("header binds");
    assert_eq!(found.len(), 1);
    assert_eq!((&found[0].uri, found[0].range.start), (&extension, header));
    let hover = hover_native(&ws, &extension, inside_header).unwrap();
    let hover = hover.map(|h| h.contents).unwrap_or_default();
    assert!(
        hover.contains("Bank Deposits") && hover.contains("enum value"),
        "{hover}"
    );
    assert!(!hover.to_lowercase().contains("page"), "{hover}");
    let mut uses: Vec<_> = references(&ws, &extension, inside_header, true)
        .unwrap()
        .into_iter()
        .map(|location| (location.uri, location.range.start))
        .collect();
    uses.sort_by_key(|(uri, p)| (uri.to_string(), p.line, p.character));
    let mut expected = vec![
        (extension.clone(), header),
        (user.clone(), at(user_source, "\"Bank Deposits\";")),
    ];
    expected.sort_by_key(|(uri, p)| (uri.to_string(), p.line, p.character));
    assert_eq!(uses, expected);
}

/// Both files declare `codeunit Dup`, a compile error. The call in the second
/// file goes to the member of the object it sits in.
#[test]
fn a_duplicate_object_resolves_to_the_caller_s_own_declaration() {
    let ws = Workspace::new();
    let first = "codeunit 50100 Dup
{
    procedure Ping() begin end;
}";
    let second = "codeunit 50100 Dup
{
    procedure Ping() begin end;

    procedure Run()
    var D: Codeunit Dup;
    begin
        D.Ping();
    end;
}";
    let _first = open(&ws, "dup_own_a", first);
    let caller = open(&ws, "dup_own_b", second);
    let found = definition(&ws, &caller, at(second, "Ping();"))
        .unwrap()
        .expect("call resolves");
    assert_eq!(found.len(), 1);
    assert_eq!(
        (&found[0].uri, found[0].range.start),
        (&caller, at(second, "Ping() begin"))
    );
}

/// A table extension may share its name with a table it does not extend. It
/// is a different object, so it does not join the table's duplicate set.
#[test]
fn a_table_extension_with_a_table_s_name_is_not_a_duplicate_of_it() {
    let ws = Workspace::new();
    let table = "table 50100 Foo
{
    fields { field(1; \"No.\"; Code[20]) { } }
    procedure Ping() begin end;
}";
    let extension = "tableextension 50101 Foo extends Customer
{
    procedure Ping() begin end;
}";
    let text = "codeunit 50102 Caller
{
    procedure Run()
    var R: Record Foo;
    begin
        R.Ping();
    end;
}";
    let owner = open(&ws, "dup_ext_z", table);
    let _extension = open(&ws, "dup_ext_a", extension);
    let caller = open(&ws, "dup_ext_c", text);
    let found = definition(&ws, &caller, at(text, "Ping();"))
        .unwrap()
        .expect("call resolves");
    assert_eq!(found.len(), 1);
    assert_eq!(
        (&found[0].uri, found[0].range.start),
        (&owner, at(table, "Ping()"))
    );
}

/// The second file declares a page and a table named Foo, and the table is a
/// duplicate of the first file's. The call binds to the first table, and the
/// references of the second table's procedure still list it.
#[test]
fn references_of_a_duplicate_table_next_to_a_page_of_its_name_list_the_twin_s_uses() {
    let ws = Workspace::new();
    let twin = "table 50100 Foo
{
    fields { field(1; \"No.\"; Code[20]) { } }
    procedure Ping() begin end;
}";
    let mixed = "page 50100 Foo
{
    procedure Ping() begin end;
}

table 50100 Foo
{
    fields { field(1; \"No.\"; Code[20]) { } }
    procedure Ping() begin end;
}";
    let text = "codeunit 50102 Caller
{
    procedure Run()
    var R: Record Foo;
    begin
        R.Ping();
    end;
}";
    let _twin = open(&ws, "dup_kind_a", twin);
    let mixed_uri = open(&ws, "dup_kind_b", mixed);
    let caller = open(&ws, "dup_kind_c", text);
    let (_, table_part) = mixed.split_once("table 50100").unwrap();
    let table_ping = at(mixed, &format!("table 50100{table_part}"));
    let table_ping = Position {
        line: table_ping.line + 3,
        character: at(mixed, "Ping()").character,
    };
    let uses = references(&ws, &mixed_uri, table_ping, false).unwrap();
    let uses: Vec<_> = uses
        .iter()
        .map(|location| (&location.uri, location.range.start))
        .collect();
    assert_eq!(uses, [(&caller, at(text, "Ping();"))]);
}

/// Two codeunits in one file are two objects: B cannot call A's local
/// procedure, so only the public overload fits `A.P(1)`.
#[test]
fn a_call_from_another_object_in_the_same_file_skips_local_overloads() {
    let ws = Workspace::new();
    let source = "codeunit 50100 A
{
    local procedure P(a: Integer) begin end;
    procedure P(b: Text) begin end;
}

codeunit 50101 B
{
    procedure Run()
    var X: Codeunit A;
    begin
        X.P(1);
    end;
}";
    let uri = open(&ws, "two_objects", source);
    let found = definition(&ws, &uri, at(source, "P(1)"))
        .unwrap()
        .expect("call resolves");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].range.start, at(source, "P(b: Text)"));
}

#[test]
fn unresolved_names_do_not_treat_another_use_as_a_declaration() {
    let ws = Workspace::new();
    let table = open(
        &ws,
        "Customer",
        "table 50101 Customer { fields { field(1; Name; Text[100]) {} } }",
    );
    let source = "codeunit 50100 Caller {
        procedure Show()
        var Current: Record Customer;
        begin
            Message(Current.Name);
            Message(Name);
            Message(Name, 1);
        end;
    }";
    let uri = open(&ws, "Caller", source);
    for needle in ["Name);\n            Message(Name, 1)", "Name, 1"] {
        let site = at(source, needle);
        assert!(definition(&ws, &uri, site).unwrap().is_none(), "{needle}");
        assert!(references(&ws, &uri, site, true).unwrap().is_empty());
        assert!(prepare_rename(&ws, &uri, site).is_none());
        assert!(rename(&ws, &uri, site, "FullName").unwrap().is_none());
    }
    let member = at(source, "Name);");
    let target = definition(&ws, &uri, member).unwrap().unwrap();
    assert_eq!(target[0].uri, table);
    assert_eq!(references(&ws, &uri, member, true).unwrap().len(), 2);
}
