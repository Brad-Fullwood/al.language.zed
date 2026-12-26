//! Exercise the indexed path. An open document without an index entry
//! deliberately uses the full walk instead.

use super::{code_lens, references, CodeLensKind};
use crate::queries::pass_rows::pass_work;
use crate::queries::transaction_lint::tests::open_and_index;
use al_workspace::Workspace;
use url::Url;

fn uri(name: &str) -> Url {
    Url::parse(&format!("file:///project/{name}.al")).unwrap()
}

fn index(ws: &Workspace, name: &str, text: &str) {
    ws.file_index
        .add_file(uri(name).to_file_path().unwrap(), text.to_owned());
    ws.mark_generation_changed();
}

fn counts(ws: &Workspace, doc: &Url) -> Vec<usize> {
    code_lens(ws, doc)
        .unwrap()
        .into_iter()
        .filter_map(|lens| match lens.kind {
            CodeLensKind::Reference(n) => Some(n),
            _ => None,
        })
        .collect()
}

#[test]
fn first_request_walks_only_possible_callers_and_tracks_edits() {
    let ws = Workspace::new();
    let doc = uri("Posting");
    let posting = r#"codeunit 50100 Posting
{
    procedure NeverCalled() begin end;
    procedure PrintInvoice() begin end;
}"#;
    open_and_index(&ws, &doc, posting);
    for n in 0..20 {
        index(
            &ws,
            &format!("Other{n}"),
            &format!(
                "codeunit {} Other{n} {{ procedure OtherCall() begin Message('x'); end; }}",
                50200 + n
            ),
        );
    }
    let caller = r#"codeunit 50101 Caller
{
    procedure Invoke()
    var
        P: Codeunit Posting;
    begin
        P.printINVOICE();
        P.PrintInvoice;
        Message('unrelated');
    end;
}"#;
    index(&ws, "Caller", caller);
    assert_eq!(counts(&ws, &doc), [0, 2]);
    let first = pass_work(&ws);
    assert_eq!((first.lens_declarations, first.lens_sites), (2, 2));

    // The untouched caller still binds to the same declaration after it moves.
    open_and_index(
        &ws,
        &doc,
        &posting.replace("    procedure Print", "\n    procedure Print"),
    );
    assert_eq!(counts(&ws, &doc), [0, 2]);
    let edited = pass_work(&ws) - first;
    assert_eq!((edited.lens_declarations, edited.lens_sites), (1, 1));

    index(&ws, "Caller", "codeunit 50101 Caller { }");
    assert_eq!(counts(&ws, &doc), [0, 0]);
    index(&ws, "Caller", caller);
    assert_eq!(counts(&ws, &doc), [0, 2]);
}

#[test]
fn an_older_request_cannot_publish_counts_for_a_renamed_procedure() {
    let ws = Workspace::new();
    let doc = uri("Posting");
    let original = "codeunit 50100 Posting { procedure OldName() begin OldName(); end; }";
    open_and_index(&ws, &doc, original);
    let earlier = ws.generation_revision();
    open_and_index(&ws, &doc, &original.replace("OldName", "NewName"));
    // The first request extracted OldName just before the edit landed.
    super::reference_counts(&ws, &doc, &["OldName"], earlier).unwrap();
    assert!(ws.code_lens_reference_counts.read().unwrap().is_none());
    assert_eq!(counts(&ws, &doc), [1]);
}

#[test]
fn switching_documents_with_the_same_candidates_rebinds_their_calls() {
    let ws = Workspace::new();
    let a = uri("A");
    let b = uri("B");
    open_and_index(
        &ws,
        &a,
        "codeunit 50100 A { procedure Alpha() var X: Codeunit B; begin X.Beta(); end; }",
    );
    open_and_index(
        &ws,
        &b,
        "codeunit 50101 B { procedure Beta() var X: Codeunit A; begin X.Alpha(); X.Alpha(); end; }",
    );
    assert_eq!(counts(&ws, &a), [2]);
    assert_eq!(counts(&ws, &b), [1]);
    assert_eq!(counts(&ws, &a), [2]);
}

#[test]
fn a_skipped_factory_can_change_the_receiver_of_a_cached_call() {
    let ws = Workspace::new();
    let doc = uri("Posting");
    open_and_index(
        &ws,
        &doc,
        "codeunit 50100 Posting { procedure SendInvoice() begin end; }",
    );
    index(
        &ws,
        "Other",
        "codeunit 50101 Other { procedure SendInvoice() begin end; }",
    );
    index(&ws, "Caller", "codeunit 50102 Caller { procedure Invoke() var F: Codeunit Factory; begin F.Create().SendInvoice(); end; }");
    let factory = "codeunit 50103 Factory { procedure Create(): Codeunit Posting begin end; }";
    index(&ws, "Factory", factory);
    assert_eq!(counts(&ws, &doc), [1]);
    assert_eq!(pass_work(&ws).lens_declarations, 3);
    index(&ws, "Factory", &factory.replace("Posting", "Other"));
    assert_eq!(counts(&ws, &doc), [0]);
    index(&ws, "Factory", factory);
    assert_eq!(counts(&ws, &doc), [1]);
}

#[test]
fn subscriber_literals_bind_to_the_named_object_after_an_edit() {
    let ws = Workspace::new();
    let doc = uri("Publishers");
    open_and_index(
        &ws,
        &doc,
        r#"codeunit 50100 FirstPublisher
{
    [IntegrationEvent(false, false)]
    procedure OnAfterShip() begin end;
}
codeunit 50101 SecondPublisher
{
    [IntegrationEvent(false, false)]
    procedure OnAfterShip() begin end;
}"#,
    );
    let subscriber = r#"codeunit 50102 Listener
{
    [EventSubscriber(ObjectType::Codeunit, Codeunit::SecondPublisher, 'onAFTERship', '', false, false)]
    local procedure HandleShip() begin end;
}"#;
    index(&ws, "Listener", subscriber);
    assert_eq!(counts(&ws, &doc), [0, 1]);
    let lenses = code_lens(&ws, &doc).unwrap();
    assert!(lenses
        .iter()
        .any(|lens| lens.kind == CodeLensKind::Subscribers(1)));
    index(
        &ws,
        "Listener",
        &subscriber.replace("SecondPublisher", "FirstPublisher"),
    );
    assert_eq!(counts(&ws, &doc), [1, 0]);
    index(
        &ws,
        "Listener",
        &subscriber.replace("onAFTERship", "AnotherEvent"),
    );
    assert_eq!(counts(&ws, &doc), [0, 0]);
}

#[test]
fn overloads_and_escaped_identifiers_match_the_unfiltered_bindings() {
    for name in [
        "PostEntry",
        "\"Print (A+B)\"",
        "\"Übersicht\"",
        "\"Say \"\"Yes\"\" Today\"",
    ] {
        let ws = Workspace::new();
        let doc = uri("Posting");
        let posting = format!("codeunit 50100 Posting {{ procedure {name}() begin end;\nprocedure {name}(N: Integer) begin end; }}");
        open_and_index(&ws, &doc, &posting);
        index(&ws, "Caller", &format!("codeunit 50101 Caller {{ procedure Invoke() var P: Codeunit Posting; begin P.{name}(); P.{name}(1); end; }}"));
        let actual = code_lens(&ws, &doc).unwrap();
        let full = references::build_reference_counts(&ws, &doc).unwrap();
        assert_eq!(actual.len(), 2, "{name}");
        let mut total = 0;
        for lens in actual {
            let count = super::reference_count_for_declaration(&doc, lens.range.start, &full);
            assert_eq!(lens.kind, CodeLensKind::Reference(count), "{name}");
            total += count;
        }
        assert_eq!(total, 2, "{name}");
    }
}

#[test]
fn changing_an_overload_signature_invalidates_an_untouched_caller() {
    let ws = Workspace::new();
    let doc = uri("Posting");
    let posting = "codeunit 50100 Posting { procedure PostEntry() begin end;\nprocedure PostEntry(N: Integer) begin end; }";
    open_and_index(&ws, &doc, posting);
    index(&ws, "Caller", "codeunit 50101 Caller { procedure Invoke() var P: Codeunit Posting; begin P.PostEntry(); end; }");
    assert_eq!(counts(&ws, &doc).iter().sum::<usize>(), 1);
    let first = pass_work(&ws);
    open_and_index(
        &ws,
        &doc,
        &posting.replace("(N: Integer)", "(N: Integer; S: Text)"),
    );
    assert_eq!(counts(&ws, &doc).iter().sum::<usize>(), 1);
    let edited = pass_work(&ws) - first;
    assert_eq!((edited.lens_declarations, edited.lens_sites), (1, 2));
}

#[test]
fn cancelled_first_request_publishes_no_counts() {
    let ws = Workspace::new();
    let doc = uri("Posting");
    open_and_index(
        &ws,
        &doc,
        "codeunit 50100 Posting { procedure PostEntry() begin PostEntry(); end; }",
    );
    let cancel = al_project::cancel::CancelFlag::default();
    cancel.cancel();
    let error = al_project::cancel::run_with(&cancel, || code_lens(&ws, &doc))
        .err()
        .unwrap();
    assert_eq!(error, references::CANCELLED);
    assert!(ws.code_lens_reference_counts.read().unwrap().is_none());
    assert_eq!(pass_work(&ws).lens_declarations, 0);
    assert_eq!(counts(&ws, &doc), [1]);
}

#[test]
fn changing_defaults_or_namespace_rebinds_untouched_callers() {
    let ws = Workspace::new();
    let doc = uri("Posting");
    let posting = "namespace Sample.Tools;
        codeunit 50100 Posting {
            procedure SendInvoice() begin end;
            procedure SendInvoice(N: Integer) begin end;
        }";
    open_and_index(&ws, &doc, posting);
    index(
        &ws,
        "Caller",
        "codeunit 50101 Caller {
        procedure Invoke() var P: Codeunit Sample.Tools.Posting;
        begin P.SendInvoice(); end;
    }",
    );
    assert_eq!(counts(&ws, &doc), [1, 0]);
    open_and_index(&ws, &doc, &posting.replace("N: Integer", "N: Integer := 1"));
    assert!(
        counts(&ws, &doc).is_empty(),
        "the call now matches both overloads"
    );
    open_and_index(&ws, &doc, posting);
    assert_eq!(counts(&ws, &doc), [1, 0]);
    open_and_index(
        &ws,
        &doc,
        &posting.replace("Sample.Tools", "Another.Namespace"),
    );
    assert_eq!(counts(&ws, &doc), [0, 0]);
}

#[test]
fn generated_procedures_do_not_bind_the_rest_of_the_workspace() {
    let ws = Workspace::new();
    let doc = uri("Posting");
    let mut posting = String::from("codeunit 50100 Posting\n{\n");
    for n in 0..320 {
        posting.push_str(&format!(
            "    procedure CheckSalesPostingStatusForCustomer{n:04}() begin end;\n"
        ));
    }
    posting.push('}');
    open_and_index(&ws, &doc, &posting);
    index(&ws, "Caller", "codeunit 50101 Caller { procedure Invoke() var P: Codeunit Posting; begin P.CheckSalesPostingStatusForCustomer0000(); P.CheckSalesPostingStatusForCustomer0319(); end; }");
    index(
        &ws,
        "Other",
        "codeunit 50102 Other { procedure Invoke() begin Message('unrelated'); end; }",
    );
    let actual = counts(&ws, &doc);
    assert_eq!(actual.len(), 320);
    assert_eq!(actual[0], 1);
    assert_eq!(actual[319], 1);
    assert_eq!(actual.iter().sum::<usize>(), 2);
    let work = pass_work(&ws);
    assert_eq!((work.lens_declarations, work.lens_sites), (2, 2));
}

#[test]
fn many_similar_procedures_reject_unrelated_calls_with_the_same_prefix() {
    use crate::queries::identifier_set_prefilter;
    let workspace = Workspace::new();
    let names = (0..850)
        .map(|i| format!("OnBeforePostSalesLineAndUpdateCustomerLedgerEntry{i}"))
        .collect::<Vec<_>>();
    let inputs = names.iter().map(String::as_str).collect::<Vec<_>>();
    let filter = identifier_set_prefilter(&workspace, &inputs).unwrap();
    assert!(filter.is_match(b"Post.onbeforepostsaleslineandupdatecustomerledgerentry849();"));
    assert!(
        filter.is_match(b"EventSubscriber('OnBeforePostSalesLineAndUpdateCustomerLedgerEntry1')")
    );
    assert!(!filter.is_match(b"Post.OnBeforePostSalesLineAndUpdateCustomerLedgerEntryOther();"));
    for exceptional in ["", "O'Brien", "Quote\"Name", "Größe"] {
        assert!(identifier_set_prefilter(&workspace, &["Good", exceptional]).is_none());
    }
    let huge = "a".repeat(256 * 1024);
    assert!(identifier_set_prefilter(&workspace, &[&huge]).is_none());
}

#[test]
fn the_same_prefix_in_two_documents_does_not_share_filtered_sites() {
    let ws = Workspace::new();
    let a = uri("A");
    let b = uri("B");
    let prefix = "CheckSalesPostingStatusForCustomer";
    open_and_index(&ws, &a, &format!("codeunit 50100 A {{ procedure {prefix}A() var X: Codeunit B; begin X.{prefix}B(); end; }}"));
    open_and_index(&ws, &b, &format!("codeunit 50101 B {{ procedure {prefix}B() var X: Codeunit A; begin X.{prefix}A(); X.{prefix}A(); end; }}"));
    assert_eq!(counts(&ws, &a), [2]);
    assert_eq!(counts(&ws, &b), [1]);
    assert_eq!(counts(&ws, &a), [2]);
}
