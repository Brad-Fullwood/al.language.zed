use super::*;

fn pure_logic_body() -> &'static str {
    "procedure TestSomething()
    begin
        Assert.AreEqual(1, 1);
    end;"
}

#[test]
fn pure_logic_is_interp() {
    let (decision, reasons) = classify_body(pure_logic_body());
    assert_eq!(decision, RoutingDecision::Interp);
    assert!(reasons.is_empty(), "expected no disqualifying reasons");
}

#[test]
fn record_insert_promotes_to_interp_record() {
    let body = "procedure T() begin Customer.Insert(true); end;";
    let (decision, reasons) = classify_body(body);
    assert_eq!(decision, RoutingDecision::InterpRecord);
    assert!(reasons.iter().any(|r| r.message.contains("Insert")));
}

#[test]
fn http_client_promotes_to_live_bc() {
    let body = "procedure T() var Client: HttpClient; begin end;";
    let (decision, _reasons) = classify_body(body);
    assert_eq!(decision, RoutingDecision::LiveBc);
}

#[test]
fn commit_forces_live_bc() {
    let body = "procedure T() begin Customer.Insert(true); Commit; end;";
    let (decision, reasons) = classify_body(body);
    assert_eq!(decision, RoutingDecision::LiveBc);
    assert!(reasons.len() >= 2);
}

#[test]
fn codeunit_run_forces_live_bc_even_with_literal_id() {
    let body = "procedure T() begin Codeunit.Run(50100); end;";
    let (decision, _reasons) = classify_body(body);
    assert_eq!(decision, RoutingDecision::LiveBc);
}

#[test]
fn report_and_xmlport_force_live_bc() {
    for body in [
        "procedure T() begin Report.Run(50100); end;",
        "procedure T() begin XmlPort.Run(50100); end;",
        "procedure T() begin Page.Run(50100); end;",
    ] {
        let (decision, _reasons) = classify_body(body);
        assert_eq!(decision, RoutingDecision::LiveBc, "body: {body}");
    }
}

#[test]
fn flowfield_calc_promotes_to_interp_record() {
    let body = "procedure T() begin Customer.CalcFields(Balance); end;";
    let (decision, _reasons) = classify_body(body);
    assert_eq!(decision, RoutingDecision::InterpRecord);
}

#[test]
fn pure_arithmetic_stays_interp() {
    let body = "procedure T() var x: Integer; begin x := 1 + 2; end;";
    let (decision, _reasons) = classify_body(body);
    assert_eq!(decision, RoutingDecision::Interp);
}

#[test]
fn case_insensitive_matching() {
    let body = "procedure T() begin CUSTOMER.INSERT(TRUE); end;";
    let (decision, _) = classify_body(body);
    assert_eq!(decision, RoutingDecision::InterpRecord);
}

#[test]
fn rank_ordering_is_transitive() {
    assert_eq!(
        RoutingDecision::Interp.max(RoutingDecision::InterpRecord),
        RoutingDecision::InterpRecord
    );
    assert_eq!(
        RoutingDecision::InterpRecord.max(RoutingDecision::LiveBc),
        RoutingDecision::LiveBc
    );
    assert_eq!(
        RoutingDecision::Interp.max(RoutingDecision::LiveBc),
        RoutingDecision::LiveBc
    );
}

#[test]
fn as_str_is_stable() {
    assert_eq!(RoutingDecision::Interp.as_str(), "interp");
    assert_eq!(RoutingDecision::InterpRecord.as_str(), "interpRecord");
    assert_eq!(RoutingDecision::LiveBc.as_str(), "liveBc");
}

#[test]
fn both_interpreter_tiers_run_locally() {
    assert!(RoutingDecision::Interp.runs_locally());
    assert!(RoutingDecision::InterpRecord.runs_locally());
    assert!(!RoutingDecision::LiveBc.runs_locally());
}

#[test]
fn interp_record_execution_note_says_local_record_runtime() {
    let note = RoutingDecision::InterpRecord.execution_note();
    assert!(
        note.contains("locally"),
        "InterpRecord note must mention local execution, got: {note:?}"
    );
    assert!(
        note.contains("record"),
        "InterpRecord note must identify the record runtime, got: {note:?}"
    );
    assert!(RoutingDecision::Interp.execution_note().contains("locally"));
    assert!(RoutingDecision::LiveBc.execution_note().contains("live BC"));
}

#[test]
fn extracts_quoted_and_bare_record_subtypes() {
    let body = r#"
        procedure T()
        var
            Customer: Record Customer;
            Entry: Record "Native Entry";
        begin
        end;
    "#;
    assert_eq!(
        record_subtypes(body),
        vec!["Customer".to_string(), "Native Entry".to_string()]
    );
}

#[test]
fn temporary_record_type_keeps_only_the_table_subtype() {
    assert_eq!(
        split_type_reference(r#"Record "Native Entry" temporary"#),
        ("Record".to_string(), Some("Native Entry".to_string()))
    );
}

#[test]
fn record_word_in_error_text_is_not_a_table_declaration() {
    let body = r#"procedure T()
    begin
        Error('record not found');
    end;"#;
    assert!(record_subtypes(body).is_empty());
    assert_eq!(classify_body(body).0, RoutingDecision::Interp);
}

#[test]
fn package_record_promotes_the_whole_shared_codeunit_to_live_bc() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/NativeEntry.Table.al"),
        r#"table 50130 "Native Entry"
{
fields { field(1; "No."; Code[20]) { } }
keys { key(PK; "No.") { } }
}
"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/RecordTests.Codeunit.al"),
        r#"codeunit 50131 "Record Tests"
{
Subtype = Test;
[Test]
procedure WorkspaceRecord()
var
    Entry: Record "Native Entry";
begin
    Entry.Insert();
end;

[Test]
procedure PackageRecord()
var
    Customer: Record Customer;
begin
    Customer.Insert();
end;
}
"#
        .to_string(),
    );

    let classified = classify_all(&workspace).unwrap();
    let local = classified
        .iter()
        .find(|result| result.method_name == "WorkspaceRecord")
        .expect("workspace record classification");
    assert_eq!(
        local.decision,
        RoutingDecision::LiveBc,
        "shared codeunit state must not split workspace-record and live methods"
    );
    assert!(
        local
            .reasons
            .iter()
            .any(|reason| reason.message.contains("shared globals")),
        "local-capable method must explain codeunit promotion: {:?}",
        local.reasons
    );

    let package = classified
        .iter()
        .find(|result| result.method_name == "PackageRecord")
        .expect("package record classification");
    assert_eq!(package.decision, RoutingDecision::LiveBc);
    assert!(
        package
            .reasons
            .iter()
            .any(|reason| reason.message.contains("without a workspace table")),
        "unexpected reasons: {:?}",
        package.reasons
    );
}

#[test]
fn routing_follows_transitive_workspace_helpers() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/DeepEntry.Table.al"),
        r#"table 50150 "Deep Entry"
{
fields { field(1; "No."; Code[20]) { } }
keys { key(PK; "No.") { } }
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/DeepHelper.Codeunit.al"),
        r#"codeunit 50151 "Deep Helper"
{
procedure TouchRecord()
var Entry: Record "Deep Entry";
begin
    Entry.Insert();
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/MiddleHelper.Codeunit.al"),
        r#"codeunit 50152 "Middle Helper"
{
procedure Run()
var Helper: Codeunit "Deep Helper";
begin
    Helper.TouchRecord();
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/GraphTests.Codeunit.al"),
        r#"codeunit 50153 "Graph Tests"
{
Subtype = Test;
[Test]
procedure CallsTwoHelpers()
var Helper: Codeunit "Middle Helper";
begin
    Helper.Run();
end;
}"#
        .to_string(),
    );

    let result = classify_all(&workspace).unwrap().remove(0);
    assert_eq!(result.decision, RoutingDecision::InterpRecord);
    assert!(
        result
            .reasons
            .iter()
            .any(|reason| reason.message.contains("reachable procedure")),
        "expected a transitive reason: {:?}",
        result.reasons
    );
    assert!(
        result
            .reasons
            .iter()
            .filter_map(|reason| reason.line)
            .all(|line| line >= 1),
        "routing reasons must use one-based source lines: {:?}",
        result.reasons
    );
}

#[test]
fn list_count_is_not_misclassified_as_record_count() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/ListTests.Codeunit.al"),
        r#"codeunit 50154 "List Tests"
{
Subtype = Test;
[Test]
procedure CountsAList()
var Values: List of [Integer]; N: Integer;
begin
    Values.Add(1);
    N := Values.Count();
end;
}"#
        .to_string(),
    );
    assert_eq!(
        classify_all(&workspace).unwrap()[0].decision,
        RoutingDecision::Interp
    );
}

#[test]
fn unsupported_list_method_routes_to_live_bc() {
    let workspace = Workspace::new();
    for (id, name, body) in [
        (50166, "Unsupported", "Values.Sort();"),
        (50168, "VarRange", "Values.GetRange(1, 0, Copy);"),
        (
            50169,
            "ReturnedRange",
            "Values.AddRange(1, 2);\n    Copy := Values.GetRange(1, 2);\n    Copy.Reverse();",
        ),
    ] {
        workspace.file_index.add_file(
            std::path::PathBuf::from(format!("/tmp/{name}.Codeunit.al")),
            format!(
                r#"codeunit {id} "{name}"
{{
Subtype = Test;
[Test]
procedure {name}()
var Values: List of [Integer];
    Copy: List of [Integer];
begin
    {body}
end;
}}"#
            ),
        );
    }
    let results = classify_all(&workspace).unwrap();
    let decision = |name: &str| {
        results
            .iter()
            .find(|result| result.method_name == name)
            .unwrap_or_else(|| panic!("{name} was not classified"))
    };
    for (name, reason) in [
        ("Unsupported", "unsupported List.Sort"),
        ("VarRange", "List.GetRange with a var result list"),
    ] {
        let result = decision(name);
        assert_eq!(result.decision, RoutingDecision::LiveBc, "{name}");
        assert!(
            result
                .reasons
                .iter()
                .any(|found| found.message.contains(reason)),
            "{name}: unexpected reasons: {:?}",
            result.reasons
        );
    }
    let returned = decision("ReturnedRange");
    assert_ne!(
        returned.decision,
        RoutingDecision::LiveBc,
        "{:?}",
        returned.reasons
    );
}

#[test]
fn unsupported_structured_type_method_routes_to_live_bc() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/BigTextRoutingTests.Codeunit.al"),
        r#"codeunit 50167 "BigText Routing Tests"
{
Subtype = Test;
[Test]
procedure AddsText()
var Payload: BigText;
begin
    Payload.AddText('x');
end;
}"#
        .to_string(),
    );
    let result = classify_all(&workspace).unwrap().remove(0);
    assert_eq!(result.decision, RoutingDecision::LiveBc);
    assert!(
        result.reasons.iter().any(|reason| reason
            .message
            .contains("outside the verified local runtime")),
        "unexpected reasons: {:?}",
        result.reasons
    );
}

#[test]
fn unresolved_member_receiver_routes_to_live_bc() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/UnresolvedTests.Codeunit.al"),
        r#"codeunit 50161 "Unresolved Tests"
{
Subtype = Test;
[Test]
procedure CallsUnknownReceiver()
begin
    Mystery.DoSomething();
end;
}"#
        .to_string(),
    );

    let result = classify_all(&workspace).unwrap().remove(0);
    assert_eq!(result.decision, RoutingDecision::LiveBc);
    assert!(
        result
            .reasons
            .iter()
            .any(|reason| reason.message.contains("cannot resolve receiver")),
        "unexpected routing reasons: {:?}",
        result.reasons
    );
}

/// Table code runs locally now, so a table that declares triggers is no
/// longer refused outright: its triggers and procedures are classified like
/// any reachable code, and one that needs BC still routes the test there.
#[test]
fn table_code_is_classified_like_reachable_code() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/TriggeredEntry.Table.al"),
        r#"table 50155 "Triggered Entry"
{
fields
{
    field(1; "No."; Code[20]) { }
    field(2; Name; Text[50])
    {
        trigger OnValidate()
        begin
            TestField("No.");
        end;
    }
}
keys { key(PK; "No.") { } }
trigger OnInsert()
begin
    Name := UpperCase(Name);
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/PostingEntry.Table.al"),
        r#"table 50158 "Posting Entry"
{
fields { field(1; "No."; Code[20]) { } }
keys { key(PK; "No.") { } }
trigger OnDelete()
begin
    Page.RunModal(0);
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/TriggerTests.Codeunit.al"),
        r#"codeunit 50156 "Trigger Tests"
{
Subtype = Test;
[Test]
procedure Inserts()
var Entry: Record "Triggered Entry";
begin
    Entry."No." := 'A';
    Entry.Validate(Name, 'x');
    Entry.Insert(true);
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/PostingTests.Codeunit.al"),
        r#"codeunit 50159 "Posting Tests"
{
Subtype = Test;
[Test]
procedure Deletes()
var Entry: Record "Posting Entry";
begin
    Entry.Delete(true);
end;
}"#
        .to_string(),
    );
    let results = classify_all(&workspace).unwrap();
    let local = results
        .iter()
        .find(|result| result.method_name == "Inserts")
        .expect("insert classification");
    assert_eq!(
        local.decision,
        RoutingDecision::InterpRecord,
        "locally supported table code stays local: {:?}",
        local.reasons
    );
    let live = results
        .iter()
        .find(|result| result.method_name == "Deletes")
        .expect("delete classification");
    assert_eq!(live.decision, RoutingDecision::LiveBc);
    assert!(
        live.reasons.iter().any(|reason| reason
            .message
            .contains("reachable procedure calls Page.RunModal")),
        "unexpected reasons: {:?}",
        live.reasons
    );
}

#[test]
fn shared_codeunit_state_promotes_every_method_to_one_backend() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/SharedEntry.Table.al"),
        r#"table 50157 "Shared Entry"
{
fields { field(1; "No."; Code[20]) { } }
keys { key(PK; "No.") { } }
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/SharedTests.Codeunit.al"),
        r#"codeunit 50158 "Shared Tests"
{
Subtype = Test;
var SharedFlag: Boolean;

[Test]
procedure PureMethod()
begin
    SharedFlag := true;
end;

[Test]
procedure RecordMethod()
var Entry: Record "Shared Entry";
begin
    Entry.Insert();
end;
}"#
        .to_string(),
    );

    let results = classify_all(&workspace).unwrap();
    assert_eq!(results.len(), 2);
    assert!(results
        .iter()
        .all(|result| result.decision == RoutingDecision::InterpRecord));
    let pure = results
        .iter()
        .find(|result| result.method_name == "PureMethod")
        .expect("pure method");
    assert!(
        pure.reasons
            .iter()
            .any(|reason| reason.message.contains("shared globals")),
        "promotion must explain the shared-state reason: {:?}",
        pure.reasons
    );
}

#[test]
fn platform_handler_promotes_other_methods_through_shared_codeunit_state() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/PlatformHandlerTests.Codeunit.al"),
        r#"codeunit 50159 "Platform Handler Tests"
{
Subtype = Test;

[Test]
[HandlerFunctions('HandleNotification')]
procedure PlatformMethod()
begin
end;

[Test]
procedure OtherwisePure()
begin
end;

[SendNotificationHandler]
procedure HandleNotification(var Notification: Notification): Boolean
begin
    exit(true);
end;
}"#
        .to_string(),
    );

    let results = classify_all(&workspace).unwrap();
    assert_eq!(results.len(), 2);
    assert!(results
        .iter()
        .all(|result| result.decision == RoutingDecision::LiveBc));
    let pure = results
        .iter()
        .find(|result| result.method_name == "OtherwisePure")
        .expect("pure method");
    assert!(
        pure.reasons
            .iter()
            .any(|reason| reason.message.contains("shared globals")),
        "platform handler must promote the other method: {:?}",
        pure.reasons
    );
}

#[test]
fn deterministic_handler_attributes_remain_local() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/LocalHandlerRouting.Codeunit.al"),
        r#"codeunit 50160 "Local Handler Routing"
{
Subtype = Test;

[Test]
[HandlerFunctions('HandleMenu,HandleLink')]
procedure Dialogs()
begin
    StrMenu('First,Second', 1, 'Pick');
    Hyperlink('https://example.test');
end;

[StrMenuHandler]
procedure HandleMenu(MenuOptions: Text[1024]; var Choice: Integer; Instruction: Text[1024])
begin
    Choice := 2;
end;

[HyperlinkHandler]
procedure HandleLink(Link: Text[1024])
begin
end;
}"#
        .to_string(),
    );
    let result = classify_all(&workspace).unwrap().remove(0);
    assert_eq!(
        result.decision,
        RoutingDecision::Interp,
        "deterministic handler attributes must not create a false live fallback: {:?}",
        result.reasons
    );
}

#[test]
fn dialog_without_matching_handler_routes_to_live_bc() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/UnhandledRouting.Codeunit.al"),
        r#"codeunit 50162 "Unhandled Routing"
{
Subtype = Test;

[Test]
procedure OpensMessage()
begin
    Message('must not disappear');
end;
}"#
        .to_string(),
    );

    let result = classify_all(&workspace).unwrap().remove(0);
    assert_eq!(result.decision, RoutingDecision::LiveBc);
    assert!(
        result.reasons.iter().any(|reason| reason
            .message
            .contains("required configured local test handler")),
        "unexpected reasons: {:?}",
        result.reasons
    );
}

#[test]
fn handler_function_without_supported_attribute_routes_to_live_bc() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/InvalidHandlerRouting.Codeunit.al"),
        r#"codeunit 50163 "Invalid Handler Routing"
{
Subtype = Test;

[Test]
[HandlerFunctions('NotAHandler')]
procedure OpensMessage()
begin
    Message('must not disappear');
end;

procedure NotAHandler(MessageText: Text[1024])
begin
end;
}"#
        .to_string(),
    );

    let result = classify_all(&workspace).unwrap().remove(0);
    assert_eq!(result.decision, RoutingDecision::LiveBc);
    assert!(
        result.reasons.iter().any(|reason| reason
            .message
            .contains("exactly one supported local handler")),
        "unexpected reasons: {:?}",
        result.reasons
    );
}

#[test]
fn unimplemented_bare_global_routes_to_live_bc() {
    // The interpreter reads the language but cannot change it.
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/GlobalRouting.Codeunit.al"),
        r#"codeunit 50170 "Global Routing"
{
Subtype = Test;

[Test]
procedure UsesGlobalLanguage()
begin
    GlobalLanguage(1033);
end;
}"#
        .to_string(),
    );
    let result = classify_all(&workspace).unwrap().remove(0);
    assert_eq!(result.decision, RoutingDecision::LiveBc);
    assert!(
        result.reasons.iter().any(|reason| reason
            .message
            .contains("global 'GlobalLanguage' that the local interpreter does not implement")),
        "unexpected reasons: {:?}",
        result.reasons
    );
}

#[test]
fn implemented_builtin_and_same_object_bare_calls_stay_interp() {
    // Bare calls to interpreter builtins (shared safe-list) and to the
    // codeunit's own procedures must not be pushed to LiveBc.
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/BuiltinRouting.Codeunit.al"),
        r#"codeunit 50171 "Builtin Routing"
{
Subtype = Test;

[Test]
procedure UsesBuiltins()
var
    n: Integer;
    s: Text;
begin
    n := Abs(-5);
    n := GlobalLanguage();
    n := WindowsLanguage();
    n := StrPos('abc', 'b');
    s := IncStr('INV-001');
    Helper();
end;

procedure Helper()
begin
end;
}"#
        .to_string(),
    );
    let result = classify_all(&workspace).unwrap().remove(0);
    assert_eq!(
        result.decision,
        RoutingDecision::Interp,
        "builtin and same-object calls must stay local: {:?}",
        result.reasons
    );
}

#[test]
fn supported_text_methods_stay_local_and_unsupported_route_to_live_bc() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/TextRouting.Codeunit.al"),
        r#"codeunit 50172 "Text Routing"
{
Subtype = Test;

[Test]
procedure SupportedTextMethod()
var
    s: Text;
    found: Boolean;
begin
    s := 'abc';
    found := s.Contains('b');
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/TextRouting2.Codeunit.al"),
        r#"codeunit 50173 "Text Routing 2"
{
Subtype = Test;

[Test]
procedure UnsupportedTextMethod()
var
    s: Text;
    n: Integer;
begin
    s := 'abc';
    n := s.IndexOfAny('xb');
end;
}"#
        .to_string(),
    );
    let results = classify_all(&workspace).unwrap();
    let supported = results
        .iter()
        .find(|result| result.method_name == "SupportedTextMethod")
        .expect("supported classification");
    assert_eq!(
        supported.decision,
        RoutingDecision::Interp,
        "supported Text methods run locally: {:?}",
        supported.reasons
    );
    let unsupported = results
        .iter()
        .find(|result| result.method_name == "UnsupportedTextMethod")
        .expect("unsupported classification");
    assert_eq!(unsupported.decision, RoutingDecision::LiveBc);
    assert!(
        unsupported
            .reasons
            .iter()
            .any(|reason| reason.message.contains("unsupported Text.IndexOfAny")),
        "unexpected reasons: {:?}",
        unsupported.reasons
    );
}

#[test]
fn dictionary_methods_including_get_with_var_stay_local() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/DictRouting.Codeunit.al"),
        r#"codeunit 50174 "Dict Routing"
{
Subtype = Test;

[Test]
procedure SupportedDictMethods()
var
    d: Dictionary of [Text, Integer];
    n: Integer;
begin
    d.Add('a', 1);
    d.Set('a', 2);
    n := d.Count();
end;

[Test]
procedure UsesDictGet()
var
    d: Dictionary of [Text, Integer];
    n: Integer;
begin
    d.Add('a', 1);
    d.Get('a', n);
end;
}"#
        .to_string(),
    );
    let results = classify_all(&workspace).unwrap();
    // `Get(key, var value)` runs locally, so neither method needs live BC.
    for result in &results {
        assert_eq!(
            result.decision,
            RoutingDecision::Interp,
            "{} routed with {:?}",
            result.method_name,
            result.reasons
        );
    }
    assert_eq!(results.len(), 2);
}

/// A helper codeunit with globals runs locally now: each codeunit variable
/// is an instance with its own globals. Only a SingleInstance codeunit,
/// whose state outlives a test on BC, still needs live BC.
#[test]
fn stateful_helpers_run_locally_unless_single_instance() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/StatefulHelper.Codeunit.al"),
        r#"codeunit 50164 "Stateful Helper"
{
var Counter: Integer;

procedure Next(): Integer
begin
    Counter := Counter + 1;
    exit(Counter);
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/SessionHelper.Codeunit.al"),
        r#"codeunit 50166 "Session Helper"
{
SingleInstance = true;
var Counter: Integer;

procedure Next(): Integer
begin
    Counter := Counter + 1;
    exit(Counter);
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/StatefulHelperTests.Codeunit.al"),
        r#"codeunit 50165 "Stateful Helper Tests"
{
Subtype = Test;

[Test]
procedure UsesStatefulHelper()
var Helper: Codeunit "Stateful Helper";
begin
    Helper.Next();
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/SessionHelperTests.Codeunit.al"),
        r#"codeunit 50167 "Session Helper Tests"
{
Subtype = Test;

[Test]
procedure UsesSessionHelper()
var Helper: Codeunit "Session Helper";
begin
    Helper.Next();
end;
}"#
        .to_string(),
    );

    let results = classify_all(&workspace).unwrap();
    let local = results
        .iter()
        .find(|result| result.method_name == "UsesStatefulHelper")
        .expect("stateful classification");
    assert_eq!(
        local.decision,
        RoutingDecision::Interp,
        "{:?}",
        local.reasons
    );
    let session = results
        .iter()
        .find(|result| result.method_name == "UsesSessionHelper")
        .expect("session classification");
    assert_eq!(session.decision, RoutingDecision::LiveBc);
    assert!(
        session
            .reasons
            .iter()
            .any(|reason| reason.message.contains("is SingleInstance")),
        "unexpected reasons: {:?}",
        session.reasons
    );
}

/// `[EventSubscriber(ObjectType::Table, Database::Customer, ...)]` gave
/// "uses enum 'Database'" and "uses enum 'ObjectType'" as reasons: the
/// attribute's arguments were walked as if they ran.
#[test]
fn subscriber_attribute_arguments_are_not_enum_uses() {
    let workspace = Workspace::new();
    workspace.symbols.add_entries(&[al_symbols::SymbolEntry {
        kind: al_symbols::ObjectKind::Table,
        id: 18,
        name: "Customer".to_string(),
        package: "Base Application".to_string(),
        ..Default::default()
    }]);
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/Subs.Codeunit.al"),
        r#"codeunit 50160 Subs
{
[EventSubscriber(ObjectType::Table, Database::Customer, 'OnAfterModifyEvent', '', false, false)]
local procedure OnModify(var Rec: Record Customer)
begin
    Rec.Init();
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/SubsTests.Codeunit.al"),
        r#"codeunit 50161 "Subs Tests"
{
Subtype = Test;
[Test]
procedure ModifiesACustomer()
var Cust: Record Customer;
begin
    Cust.Modify(true);
end;
}"#
        .to_string(),
    );

    let results = classify_all(&workspace).unwrap();
    assert!(
        results.iter().any(|result| result
            .reasons
            .iter()
            .any(|reason| reason.message.contains("reachable procedure"))),
        "the subscriber must be reached for this test to mean anything: {results:?}"
    );
    for result in results {
        assert!(
            !result
                .reasons
                .iter()
                .any(|reason| reason.message.contains("'ObjectType'")
                    || reason.message.contains("'Database'")),
            "attribute arguments are not code: {:?}",
            result.reasons
        );
    }
}

#[test]
fn the_same_reason_in_one_file_is_given_once() {
    let mut reasons = Vec::new();
    for line in [3, 9] {
        push_reason(
            &mut reasons,
            RoutingReason {
                message: "uses record table 'Customer' without a workspace table definition".into(),
                file: Some("/tmp/T.al".into()),
                line: Some(line),
            },
        );
    }
    assert_eq!(reasons.len(), 1);
    assert_eq!(reasons[0].line, Some(3));
}

/// Only the last call of a chain was checked, against the first receiver's
/// type: `S.Split(',').Count()` was read as an unsupported `Text.Count` and
/// sent the whole codeunit to live BC.
#[test]
fn chained_calls_are_typed_step_by_step() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/ChainRouting.Codeunit.al"),
        r#"codeunit 50180 "Chain Routing"
{
Subtype = Test;

[Test]
procedure LocalChains()
var
    s: Text;
    parts: List of [Text];
    n: Integer;
begin
    n := s.Split(',').Count();
    s := s.Trim().ToUpper();
    s := Format(n).PadLeft(4, '0');
    s := parts.Get(1).Trim();
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/ChainRouting2.Codeunit.al"),
        r#"codeunit 50181 "Chain Routing 2"
{
Subtype = Test;

[Test]
procedure UntypedChain()
var
    parts: List of [Text];
begin
    if parts.Get(1).Contains('x') then;
end;
}"#
        .to_string(),
    );
    let results = classify_all(&workspace).unwrap();
    let local = results
        .iter()
        .find(|result| result.method_name == "LocalChains")
        .expect("local chain classification");
    assert_eq!(
        local.decision,
        RoutingDecision::Interp,
        "chains of supported steps run locally: {:?}",
        local.reasons
    );
    let untyped = results
        .iter()
        .find(|result| result.method_name == "UntypedChain")
        .expect("untyped chain classification");
    assert_eq!(untyped.decision, RoutingDecision::LiveBc);
    assert!(
        untyped
            .reasons
            .iter()
            .any(|reason| reason.message.contains("calls Contains in a chain")),
        "unexpected reasons: {:?}",
        untyped.reasons
    );
}

/// Enum methods had no local route: `C.AsInteger()` fell to "outside the
/// verified local runtime capability set" and `Colour::Blue.AsInteger()`
/// was read as a call on an object named Colour.
#[test]
fn enum_methods_on_workspace_enums_stay_local() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/Colour.Enum.al"),
        "enum 50191 Colour\n{\n    value(0; Red) { }\n    value(3; Blue) { }\n}\n".to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/EnumRouting.Codeunit.al"),
        r#"codeunit 50182 "Enum Routing"
{
Subtype = Test;

[Test]
procedure LocalEnums()
var
    C: Enum Colour;
    n: Integer;
begin
    n := C.AsInteger();
    n := Colour::Blue.AsInteger();
    C := Enum::Colour.FromInteger(3);
    n := Enum::Colour.Names().Count();
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/EnumRouting2.Codeunit.al"),
        r#"codeunit 50183 "Enum Routing 2"
{
Subtype = Test;

[Test]
procedure PackageEnum()
var
    n: Integer;
begin
    n := "Sales Document Type"::Order.AsInteger();
end;
}"#
        .to_string(),
    );
    let results = classify_all(&workspace).unwrap();
    let local = results
        .iter()
        .find(|result| result.method_name == "LocalEnums")
        .expect("local enum classification");
    assert_eq!(
        local.decision,
        RoutingDecision::Interp,
        "workspace enum methods run locally: {:?}",
        local.reasons
    );
    let package = results
        .iter()
        .find(|result| result.method_name == "PackageEnum")
        .expect("package enum classification");
    assert_eq!(package.decision, RoutingDecision::LiveBc);
    assert!(
        package.reasons.iter().any(|reason| reason
            .message
            .contains("enum 'Sales Document Type' without a workspace declaration")),
        "unexpected reasons: {:?}",
        package.reasons
    );
}

/// A `TextBuilder` was typed as Text (its type name starts with "text"), so
/// `Builder.Append(...)` was reported as an unsupported Text.Append.
#[test]
fn textbuilder_and_guid_builtins_stay_local() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/BuilderRouting.Codeunit.al"),
        r#"codeunit 50184 "Builder Routing"
{
Subtype = Test;

[Test]
procedure Builds()
var
    Builder: TextBuilder;
    Id: Guid;
    ok: Boolean;
begin
    Builder.Append('a');
    Builder.AppendLine('b');
    ok := Builder.ToText().StartsWith('a');
    Id := CreateGuid();
    ok := IsNullGuid(Id);
end;
}"#
        .to_string(),
    );
    let result = classify_all(&workspace).unwrap().remove(0);
    assert_eq!(
        result.decision,
        RoutingDecision::Interp,
        "TextBuilder and Guid builtins run locally: {:?}",
        result.reasons
    );
}

/// The router follows an event publisher to its subscribers; the local
/// runtime now runs them, so such a test stays local and its subscriber's
/// body is classified like any reachable code.
#[test]
fn published_event_subscribers_are_reached_and_run_locally() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/Pub.Codeunit.al"),
        r#"codeunit 50170 Publisher
{
procedure Post(var Total: Integer)
begin
    OnBeforePost(Total);
end;

[IntegrationEvent(false, false)]
local procedure OnBeforePost(var Total: Integer)
begin
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/Sub.Codeunit.al"),
        r#"codeunit 50171 Subscriber
{
[EventSubscriber(ObjectType::Codeunit, Codeunit::Publisher, 'OnBeforePost', '', false, false)]
local procedure AddTen(var Total: Integer)
begin
    Total += 10;
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/PubTests.Codeunit.al"),
        r#"codeunit 50172 "Pub Tests"
{
Subtype = Test;
[Test]
procedure SubscriberAdds()
var
    P: Codeunit Publisher;
    Total: Integer;
begin
    P.Post(Total);
    if Total <> 10 then
        Error('subscriber did not run');
end;
}"#
        .to_string(),
    );
    let result = classify_all(&workspace).unwrap().remove(0);
    assert_eq!(
        result.decision,
        RoutingDecision::Interp,
        "{:?}",
        result.reasons
    );
    let path = PathBuf::from("/tmp/Sub.Codeunit.al");
    let text = workspace
        .file_index
        .cached_parse_entry(&path)
        .unwrap()
        .0
        .replace("Total += 10;", "Commit();");
    workspace.file_index.add_file(path, text);
    workspace.invalidate_call_graph_only();
    let promoted = classify_all(&workspace).unwrap();
    assert_eq!(promoted[0].decision, RoutingDecision::LiveBc);
    assert_eq!(classify_all(&workspace).unwrap(), promoted);
    assert!(promoted[0]
        .reasons
        .iter()
        .any(|reason| reason.message.contains("Commit")));
}

/// A table procedure's event with IncludeSender passes the record to a
/// subscriber's `Sender` parameter, which the local runtime does, so the
/// test stays local.
#[test]
fn table_publisher_with_a_sender_subscriber_runs_locally() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/TablePub.Table.al"),
        r#"table 50280 "Table Pub"
{
fields
{
    field(1; "No."; Code[20]) { }
    field(2; Note; Text[50]) { }
}
keys { key(PK; "No.") { } }

procedure Stamp()
begin
    OnStamp(5);
end;

[IntegrationEvent(true, false)]
local procedure OnStamp(Times: Integer)
begin
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/TablePubSub.Codeunit.al"),
        r#"codeunit 50281 "Table Pub Sub"
{
[EventSubscriber(ObjectType::Table, Database::"Table Pub", 'OnStamp', '', false, false)]
local procedure OnStampSub(var Sender: Record "Table Pub"; Times: Integer)
begin
    Sender.Note := 'stamped';
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/TablePubTests.Codeunit.al"),
        r#"codeunit 50282 "Table Pub Tests"
{
Subtype = Test;
[Test]
procedure StampRunsTheSubscriber()
var
    Pub: Record "Table Pub";
begin
    Pub."No." := 'P1';
    Pub.Insert();
    Pub.Stamp();
    if Pub.Note <> 'stamped' then
        Error('subscriber did not run');
end;
}"#
        .to_string(),
    );
    let result = classify_all(&workspace).unwrap().remove(0);
    assert_eq!(
        result.decision,
        RoutingDecision::InterpRecord,
        "{:?}",
        result.reasons
    );
}

/// A subscriber that names its publisher by a bare object ID is reached like
/// one bound by name, so what it does decides the route.
#[test]
fn subscribers_bound_by_object_id_are_reached() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/IdPub.Codeunit.al"),
        r#"codeunit 50290 "Id Pub"
{
procedure Post()
begin
    OnPost();
end;

[IntegrationEvent(false, false)]
local procedure OnPost()
begin
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/IdSub.Codeunit.al"),
        r#"codeunit 50291 "Id Sub"
{
[EventSubscriber(ObjectType::Codeunit, 50290, 'OnPost', '', false, false)]
local procedure OnPostById()
begin
    Page.RunModal(0);
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/IdTests.Codeunit.al"),
        r#"codeunit 50292 "Id Tests"
{
Subtype = Test;
[Test]
procedure Posts()
var
    P: Codeunit "Id Pub";
begin
    P.Post();
end;
}"#
        .to_string(),
    );
    let result = classify_all(&workspace).unwrap().remove(0);
    assert_reaches_the_subscriber(&result);
}

/// Validate checks the field's TableRelation, which the local runtime can
/// do only for a plain relation to a workspace table.
#[test]
fn validate_on_a_relation_outside_the_workspace_routes_to_live_bc() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/Loyalty.Table.al"),
        r#"table 50190 "Loyalty Card"
{
fields
{
    field(1; "No."; Code[20]) { }
    field(2; "Customer No."; Code[20]) { TableRelation = Customer; }
    field(3; "Card No."; Code[20]) { TableRelation = "Loyalty Card"."No."; }
}
keys { key(PK; "No.") { } }

procedure Renew()
begin
    Validate("Card No.", "No.");
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/LoyaltyTests.Codeunit.al"),
        r#"codeunit 50191 "Loyalty Tests"
{
Subtype = Test;
[Test]
procedure ValidatesLocalRelation()
var Card: Record "Loyalty Card";
begin
    Card.Validate("Card No.", 'X');
    Card.Renew();
end;

[Test]
procedure ValidatesCustomer()
var Card: Record "Loyalty Card";
begin
    Card.Validate("Customer No.", '10000');
end;
}"#
        .to_string(),
    );
    let results = classify_all(&workspace).unwrap();
    // Both tests share the codeunit, so the Customer relation takes both to
    // live BC; the reason names the relation that forced it.
    let customer = results
        .iter()
        .find(|result| result.method_name == "ValidatesCustomer")
        .expect("customer classification");
    assert_eq!(customer.decision, RoutingDecision::LiveBc);
    assert!(
        customer
            .reasons
            .iter()
            .any(|reason| reason.message.contains(
                "Validate: Customer No. relates to table 'Customer', which is not in the workspace"
            )),
        "unexpected reasons: {:?}",
        customer.reasons
    );
    let local = results
        .iter()
        .find(|result| result.method_name == "ValidatesLocalRelation")
        .expect("local classification");
    assert!(
        !local
            .reasons
            .iter()
            .any(|reason| reason.message.contains("Card No.")
                || reason.message.contains("unsupported Record.Renew")),
        "a workspace relation and a table procedure are local: {:?}",
        local.reasons
    );
    assert!(
        local
            .reasons
            .iter()
            .any(|reason| reason.message.contains("calls table procedure Card.Renew")),
        "{:?}",
        local.reasons
    );
}

/// JSON types were outside the router's capability set, so any use of
/// them sent a test to live BC.
#[test]
fn json_types_and_their_chains_stay_local() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/JsonRouting.Codeunit.al"),
        r#"codeunit 50192 "Json Routing"
{
Subtype = Test;

[Test]
procedure ReadsJson()
var
    Doc: JsonObject;
    Token: JsonToken;
    Out: Text;
    ok: Boolean;
begin
    Doc.Add('name', 'x');
    ok := Doc.Get('name', Token);
    Out := Token.AsValue().AsText();
    Doc.WriteTo(Out);
    ok := Doc.SelectToken('$.name', Token);
end;
}"#
        .to_string(),
    );
    let result = classify_all(&workspace).unwrap().remove(0);
    assert_eq!(
        result.decision,
        RoutingDecision::Interp,
        "JSON runs locally: {:?}",
        result.reasons
    );
}

/// A SelectToken path the local runtime does not follow (a slice, a union)
/// sends the test to live BC. Filters, recursive descent, wildcards and a
/// path built at run time stay local.
#[test]
fn selecttoken_with_a_step_the_runtime_does_not_follow_routes_to_live_bc() {
    let classify = |statement: &str| {
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/JsonPath.Codeunit.al"),
            format!(
                r#"codeunit 50196 "Json Path Routing"
{{
Subtype = Test;

[Test]
procedure Selects()
var
    Doc: JsonObject;
    Token: JsonToken;
    Id: Text;
begin
    {statement}
end;
}}"#
            ),
        );
        classify_all(&workspace).unwrap().remove(0)
    };
    for local in [
        "Doc.SelectToken('$.items[?(@.id==''A'' && @.qty > 1)].price', Token);",
        "Doc.SelectToken('$..price', Token);",
        "Doc.SelectToken('$.items[*].price', Token);",
        "Doc.SelectToken('$.items[?(@.id==''' + Id + ''')].price', Token);",
        "Token.AsObject().SelectToken('$..price', Token);",
    ] {
        let result = classify(local);
        assert_eq!(
            result.decision,
            RoutingDecision::Interp,
            "{local}: {:?}",
            result.reasons
        );
    }
    for live in [
        "Doc.SelectToken('$.items[0:2]', Token);",
        "Doc.SelectToken('$.items[''a'',''b'']', Token);",
        "Token.AsObject().SelectToken('$.items[0:2]', Token);",
    ] {
        let result = classify(live);
        assert_eq!(
            result.decision,
            RoutingDecision::LiveBc,
            "{live}: {:?}",
            result.reasons
        );
        assert!(
            result.reasons.iter().any(|reason| reason
                .message
                .contains("is not supported by the local runtime")),
            "{live}: {:?}",
            result.reasons
        );
    }
}

/// A relation to a workspace table with a composite key and no field named
/// cannot be checked locally; the router used to keep it local, and the
/// runtime then refused it.
#[test]
fn validate_on_a_composite_key_relation_routes_to_live_bc() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/OrderLine.Table.al"),
        r#"table 50193 "Order Line"
{
fields
{
    field(1; "Document No."; Code[20]) { }
    field(2; "Line No."; Integer) { }
}
keys { key(PK; "Document No.", "Line No.") { } }
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/Shipment.Table.al"),
        r#"table 50194 Shipment
{
fields
{
    field(1; "No."; Code[20]) { }
    field(2; "Order Line"; Code[20]) { TableRelation = "Order Line"; }
}
keys { key(PK; "No.") { } }
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/ShipmentTests.Codeunit.al"),
        r#"codeunit 50195 "Shipment Tests"
{
Subtype = Test;
[Test]
procedure ValidatesOrderLine()
var Shipment: Record Shipment;
begin
    Shipment.Validate("Order Line", 'SO1');
end;
}"#
        .to_string(),
    );
    let result = classify_all(&workspace).unwrap().remove(0);
    assert_eq!(result.decision, RoutingDecision::LiveBc);
    assert!(
        result
            .reasons
            .iter()
            .any(|reason| reason.message.contains("by a composite key")),
        "{:?}",
        result.reasons
    );
}

/// A label is a constant: a table or helper codeunit whose only globals
/// are labels has no state and runs locally. A table with a real global
/// variable runs locally too, since the runtime keeps a table's globals with
/// the record variable as BC does: only a SingleInstance codeunit with
/// globals goes to live BC.
#[test]
fn label_globals_are_not_object_state() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/Labelled.Table.al"),
        r#"table 50196 "R8 Labelled"
{
fields { field(1; "No."; Code[20]) { } }
keys { key(PK; "No.") { } }
var
    NoRequiredErr: Label 'No. is required';
trigger OnInsert()
begin
    if "No." = '' then
        Error(NoRequiredErr);
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/Counted.Table.al"),
        r#"table 50197 "R8 Counted"
{
fields { field(1; "No."; Code[20]) { } }
keys { key(PK; "No.") { } }
var
    Inserted: Integer;
trigger OnInsert()
begin
    Inserted += 1;
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/LabelHelper.Codeunit.al"),
        r#"codeunit 50198 "R8 Label Helper"
{
var
    HelloLbl: Label 'Hello %1';

procedure Hello(Name: Text): Text
begin
    exit(StrSubstNo(HelloLbl, Name));
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/LabelTests.Codeunit.al"),
        r#"codeunit 50199 "R8 Label Tests"
{
Subtype = Test;
[Test]
procedure InsertsLabelled()
var L: Record "R8 Labelled";
begin
    L."No." := 'A';
    L.Insert(true);
end;
}"#
        .to_string(),
    );
    // A codeunit keeps all its tests on one backend, so each case gets its
    // own test codeunit.
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/GreetTests.Codeunit.al"),
        r#"codeunit 50201 "R8 Greet Tests"
{
Subtype = Test;
[Test]
procedure GreetsWithLabel()
var Helper: Codeunit "R8 Label Helper";
begin
    if Helper.Hello('x') <> 'Hello x' then
        Error('wrong greeting');
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/CountedTests.Codeunit.al"),
        r#"codeunit 50200 "R8 Counted Tests"
{
Subtype = Test;
[Test]
procedure InsertsCounted()
var C: Record "R8 Counted";
begin
    C."No." := 'A';
    C.Insert(true);
end;
}"#
        .to_string(),
    );
    let results = classify_all(&workspace).unwrap();
    let find = |name: &str| {
        results
            .iter()
            .find(|result| result.method_name == name)
            .unwrap_or_else(|| panic!("{name} classification"))
    };
    let labelled = find("InsertsLabelled");
    assert_eq!(
        labelled.decision,
        RoutingDecision::InterpRecord,
        "{:?}",
        labelled.reasons
    );
    let greets = find("GreetsWithLabel");
    assert_eq!(
        greets.decision,
        RoutingDecision::Interp,
        "{:?}",
        greets.reasons
    );
    let counted = find("InsertsCounted");
    assert_eq!(
        counted.decision,
        RoutingDecision::InterpRecord,
        "{:?}",
        counted.reasons
    );
}

/// A workspace with table "R8 Plain", a subscriber to `event` on it that
/// calls `Page.RunModal`, and one test codeunit whose test runs `test_body`.
/// `field_trigger` is the body of field Name's OnValidate.
fn classify_with_table_event_subscriber(
    event: &str,
    field_trigger: &str,
    test_body: &str,
) -> ClassifyResult {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/Plain.Table.al"),
        format!(
            r#"table 50210 "R8 Plain"
{{
fields
{{
    field(1; "No."; Code[20]) {{ }}
    field(2; Name; Text[50])
    {{
        trigger OnValidate()
        begin
            {field_trigger}
        end;
    }}
}}
keys {{ key(PK; "No.") {{ }} }}
}}"#
        ),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/PlainSub.Codeunit.al"),
        format!(
            r#"codeunit 50211 "R8 Plain Sub"
{{
[EventSubscriber(ObjectType::Table, Database::"R8 Plain", '{event}', '', false, false)]
local procedure OnPlainEvent(var Rec: Record "R8 Plain"; var xRec: Record "R8 Plain"; RunTrigger: Boolean)
begin
    Page.RunModal(0);
end;
}}"#
        ),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/PlainTests.Codeunit.al"),
        format!(
            r#"codeunit 50212 "R8 Plain Tests"
{{
Subtype = Test;
[Test]
procedure Runs()
var P: Record "R8 Plain";
begin
    {test_body}
end;
}}"#
        ),
    );
    classify_all(&workspace).unwrap().remove(0)
}

fn assert_reaches_the_subscriber(result: &ClassifyResult) {
    assert_eq!(
        result.decision,
        RoutingDecision::LiveBc,
        "{:?}",
        result.reasons
    );
    assert!(
        result.reasons.iter().any(|reason| reason
            .message
            .contains("reachable procedure calls Page.RunModal")),
        "{:?}",
        result.reasons
    );
}

/// Rename raises OnBeforeRenameEvent and OnAfterRenameEvent, so the test
/// reaches their subscribers.
#[test]
fn rename_reaches_the_rename_event_subscribers() {
    let result = classify_with_table_event_subscriber(
        "OnAfterRenameEvent",
        "",
        "P.\"No.\" := 'A'; P.Insert(); P.Rename('B');",
    );
    assert_reaches_the_subscriber(&result);
}

/// `Rec.Modify()` in table code modifies a row of the table itself and
/// raises its OnAfterModifyEvent.
#[test]
fn rec_record_call_in_table_code_reaches_the_tables_event_subscribers() {
    let result = classify_with_table_event_subscriber(
        "OnAfterModifyEvent",
        "Rec.Modify();",
        "P.Validate(Name, 'x');",
    );
    assert_reaches_the_subscriber(&result);
}

/// `xRec` in table code is a record of the table itself.
#[test]
fn xrec_record_call_in_table_code_reaches_the_tables_event_subscribers() {
    let result = classify_with_table_event_subscriber(
        "OnAfterModifyEvent",
        "xRec.Modify();",
        "P.Validate(Name, 'x');",
    );
    assert_reaches_the_subscriber(&result);
}

/// A bare `Modify()` in table code acts on the implicit `Rec`.
#[test]
fn bare_record_method_in_table_code_reaches_the_tables_event_subscribers() {
    let result = classify_with_table_event_subscriber(
        "OnAfterModifyEvent",
        "Modify();",
        "P.Validate(Name, 'x');",
    );
    assert_reaches_the_subscriber(&result);
}

/// `Modify;` without parentheses is the same call.
#[test]
fn bare_record_method_without_parentheses_reaches_the_tables_event_subscribers() {
    let result = classify_with_table_event_subscriber(
        "OnAfterModifyEvent",
        "Modify;",
        "P.Validate(Name, 'x');",
    );
    assert_reaches_the_subscriber(&result);
}

/// The same subscriber reached from a record call in the test itself.
#[test]
fn modify_in_the_test_reaches_the_tables_event_subscribers() {
    let result = classify_with_table_event_subscriber(
        "OnAfterModifyEvent",
        "",
        "P.\"No.\" := 'A'; P.Insert(); P.Modify();",
    );
    assert_reaches_the_subscriber(&result);
}

/// DeleteAll raises OnBeforeDeleteEvent and OnAfterDeleteEvent for each row.
#[test]
fn deleteall_reaches_the_delete_event_subscribers() {
    let result = classify_with_table_event_subscriber(
        "OnAfterDeleteEvent",
        "",
        "P.\"No.\" := 'A'; P.Insert(); P.DeleteAll();",
    );
    assert_reaches_the_subscriber(&result);
}

/// ModifyAll raises OnBeforeModifyEvent and OnAfterModifyEvent for each row.
#[test]
fn modifyall_reaches_the_modify_event_subscribers() {
    let result = classify_with_table_event_subscriber(
        "OnBeforeModifyEvent",
        "",
        "P.\"No.\" := 'A'; P.Insert(); P.ModifyAll(Name, 'x', false);",
    );
    assert_reaches_the_subscriber(&result);
}

/// A bare `DeleteAll()` in table code acts on the implicit `Rec`.
#[test]
fn bare_deleteall_in_table_code_reaches_the_tables_event_subscribers() {
    let result = classify_with_table_event_subscriber(
        "OnAfterDeleteEvent",
        "DeleteAll();",
        "P.Validate(Name, 'x');",
    );
    assert_reaches_the_subscriber(&result);
}

/// Each field's `OnValidate` shares one call-graph node, which took its
/// edges from one of them. A `Modify()` in the other field's trigger did
/// not reach the Modify subscriber, which opens a page, and the test
/// stayed local.
#[test]
fn modify_in_any_fields_onvalidate_reaches_the_tables_event_subscribers() {
    for (first, second, validated) in [("Rec.Modify();", "", "Name"), ("", "Rec.Modify();", "City")]
    {
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/TwoValidates.Table.al"),
            format!(
                r#"table 50213 "R8 Two Validates"
{{
fields
{{
    field(1; "No."; Code[20]) {{ }}
    field(2; Name; Text[50])
    {{
        trigger OnValidate()
        begin
            {first}
        end;
    }}
    field(3; City; Text[50])
    {{
        trigger OnValidate()
        begin
            {second}
        end;
    }}
}}
keys {{ key(PK; "No.") {{ }} }}
}}"#
            ),
        );
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/TwoValidatesSub.Codeunit.al"),
            r#"codeunit 50214 "R8 Two Validates Sub"
{
[EventSubscriber(ObjectType::Table, Database::"R8 Two Validates", 'OnAfterModifyEvent', '', false, false)]
local procedure OnModified(var Rec: Record "R8 Two Validates"; var xRec: Record "R8 Two Validates"; RunTrigger: Boolean)
begin
    Page.RunModal(0);
end;
}"#
            .to_string(),
        );
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/TwoValidatesTests.Codeunit.al"),
            format!(
                r#"codeunit 50215 "R8 Two Validates Tests"
{{
Subtype = Test;
[Test]
procedure Runs()
var P: Record "R8 Two Validates";
begin
    P.Validate({validated}, 'x');
end;
}}"#
            ),
        );
        let result = classify_all(&workspace).unwrap().remove(0);
        assert_reaches_the_subscriber(&result);
    }
}

/// A workspace with table "R8 Renamed", a table whose field relates to it
/// through `relation`, and a test codeunit whose test runs `test_body`.
/// "R8 Renamed" has a procedure `RenameTo` that renames the record itself.
fn classify_rename_with_relation(relation: &str, test_body: &str) -> ClassifyResult {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/Renamed.Table.al"),
        r#"table 50220 "R8 Renamed"
{
fields { field(1; "No."; Code[20]) { } }
keys { key(PK; "No.") { } }
procedure RenameTo(NewNo: Code[20])
begin
    Rename(NewNo);
end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/RenamedUse.Table.al"),
        format!(
            r#"table 50221 "R8 Renamed Use"
{{
fields
{{
    field(1; "Entry No."; Integer) {{ }}
    field(2; Kind; Option) {{ OptionMembers = Renamed,Other; }}
    field(3; "Renamed No."; Code[20]) {{ TableRelation = {relation}; }}
}}
keys {{ key(PK; "Entry No.") {{ }} }}
}}"#
        ),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/RenameTests.Codeunit.al"),
        format!(
            r#"codeunit 50222 "R8 Rename Tests"
{{
Subtype = Test;
[Test]
procedure Renames()
var R: Record "R8 Renamed";
begin
    {test_body}
end;
}}"#
        ),
    );
    classify_all(&workspace).unwrap().remove(0)
}

/// The local rename updates a field whose plain TableRelation names the
/// renamed table, so the test stays local.
#[test]
fn rename_with_a_plain_relation_to_the_table_runs_locally() {
    let result = classify_rename_with_relation(
        "\"R8 Renamed\"",
        "R.\"No.\" := 'A'; R.Insert(); R.Rename('B');",
    );
    assert_eq!(
        result.decision,
        RoutingDecision::InterpRecord,
        "{:?}",
        result.reasons
    );
}

/// A conditional relation to the renamed table is one the local rename
/// does not follow, whether the rename is in the test or in table code.
#[test]
fn rename_with_a_conditional_relation_to_the_table_routes_to_live_bc() {
    let relation = "if (Kind = const(Renamed)) \"R8 Renamed\"";
    for body in [
        "R.\"No.\" := 'A'; R.Insert(); R.Rename('B');",
        "R.\"No.\" := 'A'; R.Insert(); R.RenameTo('B');",
    ] {
        let result = classify_rename_with_relation(relation, body);
        assert_eq!(result.decision, RoutingDecision::LiveBc, "{body}");
        assert!(
            result.reasons.iter().any(|reason| reason
                .message
                .contains("Rename: field Renamed No. of table R8 Renamed Use has TableRelation")),
            "{body}: {:?}",
            result.reasons
        );
    }
}

/// A variable named `Page` or `Report` parses as an object keyword. The
/// router took `Page := ...` for the platform's Page and `Report.Append`
/// for a report call, and sent the test to live BC.
#[test]
fn variables_named_after_object_keywords_stay_local() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/Kw.Codeunit.al"),
        r#"codeunit 50300 "Kw Tests"
{
Subtype = Test;
[Test]
procedure Reads()
var
    Value: Text;
    Code: Code[10];
    Report: TextBuilder;
    Page: Integer;
begin
    Value := 'abc';
    Code := Value;
    Report.Append(Value);
    Page := Report.Length + StrLen(Code);
    if Value.ToUpper() <> Code then
        Error('x');
end;

[Test]
procedure OpensAPage()
begin
    Page.RunModal(0);
end;
}"#
        .to_string(),
    );
    let results = classify_all(&workspace).unwrap();
    let reads = results
        .iter()
        .find(|result| result.method_name == "Reads")
        .expect("Reads classification");
    assert!(
        !reads
            .reasons
            .iter()
            .any(|reason| reason.message.contains("Page") || reason.message.contains("Report")),
        "{:?}",
        reads.reasons
    );
    let opens = results
        .iter()
        .find(|result| result.method_name == "OpensAPage")
        .expect("OpensAPage classification");
    assert!(
        opens
            .reasons
            .iter()
            .any(|reason| reason.message.contains("calls Page.RunModal")),
        "{:?}",
        opens.reasons
    );
}

/// A bare call resolves against the runtime's builtins and the object's own
/// procedures. A stub catalog answers only a call on its own codeunit, so a
/// bare name that only a catalog knows has no local implementation. `Clear`
/// counted as local only because the Library - Variable Storage catalog has a
/// member of that name.
#[test]
fn bare_calls_resolve_against_builtins_and_not_stub_catalogs() {
    let classify = |statement: &str| {
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/BareCalls.Codeunit.al"),
            format!(
                r#"codeunit 50202 "Bare Call Tests"
{{
Subtype = Test;
[Test]
procedure Calls()
var
    N: Integer;
begin
    N := 5;
    {statement}
end;
}}"#
            ),
        );
        classify_all(&workspace).unwrap().remove(0)
    };
    let cleared = classify("Clear(N);");
    assert_eq!(
        cleared.decision,
        RoutingDecision::Interp,
        "{:?}",
        cleared.reasons
    );
    let stub_only = classify("N := RandInt(5);");
    assert_eq!(
        stub_only.decision,
        RoutingDecision::LiveBc,
        "{:?}",
        stub_only.reasons
    );
    assert!(
        stub_only.reasons.iter().any(|reason| reason
            .message
            .contains("calls global 'RandInt' that the local interpreter does not implement")),
        "{:?}",
        stub_only.reasons
    );
}

/// AL accepts a record method without parentheses (`R.LockTable;`), and the
/// runtime runs such a member as a call when the table declares no field of
/// that name. The router classified a record method only from a call suffix,
/// so `R.LockTable();` went to live BC while `R.LockTable;` stayed local and
/// failed at run time as a missing field. A field read, a FlowField read, a
/// supported method and a table procedure route as they did. A field a table
/// extension adds is one the runtime does not read (it loads the base table's
/// fields only), so a read of it goes to live BC with the other members the
/// runtime lacks.
#[test]
fn a_record_method_without_parentheses_routes_as_the_call_with_them() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/LockedItem.Table.al"),
        r#"table 50980 "Locked Item"
{
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Amount; Decimal) { }
        field(3; "Line Count"; Integer)
        {
            FieldClass = FlowField;
            CalcFormula = count("Locked Item");
        }
    }
    keys
    {
        key(PK; "No.") { }
    }

    procedure Stamp()
    begin
    end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/LockedItemExt.TableExt.al"),
        r#"tableextension 50981 "Locked Item Ext" extends "Locked Item"
{
    fields
    {
        field(50000; "Ext Note"; Text[50]) { }
    }
}"#
        .to_string(),
    );
    for (id, name, body) in [
        (50982, "WithParens", "R.LockTable();"),
        (50983, "WithoutParens", "R.LockTable;"),
        (50984, "SupportedWithoutParens", "R.Insert;"),
        (50985, "TableProcedureWithoutParens", "R.Stamp;"),
        (50986, "FieldRead", "if R.\"No.\" = '' then R.Amount := 1;"),
        (
            50987,
            "FlowFieldRead",
            "if R.\"Line Count\" = 0 then R.Amount := 1;",
        ),
        (
            50988,
            "ExtensionFieldRead",
            "if R.\"Ext Note\" = '' then R.Amount := 1;",
        ),
    ] {
        workspace.file_index.add_file(
            std::path::PathBuf::from(format!("/tmp/{name}.Codeunit.al")),
            format!(
                r#"codeunit {id} "{name}"
{{
Subtype = Test;
[Test]
procedure {name}()
var R: Record "Locked Item";
begin
    R."No." := 'A';
    {body}
end;
}}"#
            ),
        );
    }
    let results = classify_all(&workspace).unwrap();
    let result = |name: &str| {
        results
            .iter()
            .find(|result| result.method_name == name)
            .unwrap_or_else(|| panic!("no classification for {name}"))
    };
    let messages = |name: &str| -> Vec<&str> {
        result(name)
            .reasons
            .iter()
            .map(|reason| reason.message.as_str())
            .collect()
    };
    let unsupported = "calls unsupported Record.LockTable (requires BC semantics)";

    assert_eq!(result("WithParens").decision, RoutingDecision::LiveBc);
    assert!(
        messages("WithParens").contains(&unsupported),
        "{:?}",
        messages("WithParens")
    );
    assert_eq!(
        result("WithoutParens").decision,
        RoutingDecision::LiveBc,
        "{:?}",
        messages("WithoutParens")
    );
    assert!(
        messages("WithoutParens").contains(&unsupported),
        "{:?}",
        messages("WithoutParens")
    );

    assert_eq!(
        result("SupportedWithoutParens").decision,
        RoutingDecision::InterpRecord
    );
    assert!(
        messages("SupportedWithoutParens").contains(&"calls supported Record.Insert"),
        "{:?}",
        messages("SupportedWithoutParens")
    );
    assert_eq!(
        result("TableProcedureWithoutParens").decision,
        RoutingDecision::InterpRecord
    );
    assert!(
        messages("TableProcedureWithoutParens").contains(&"calls table procedure R.Stamp"),
        "{:?}",
        messages("TableProcedureWithoutParens")
    );

    for name in ["FieldRead", "FlowFieldRead"] {
        assert_eq!(
            result(name).decision,
            RoutingDecision::InterpRecord,
            "{name}"
        );
        assert!(
            messages(name)
                .iter()
                .all(|message| !message.contains("Record.")),
            "{name}: a field read is not a call: {:?}",
            messages(name)
        );
    }

    assert_eq!(
        result("ExtensionFieldRead").decision,
        RoutingDecision::LiveBc,
        "{:?}",
        messages("ExtensionFieldRead")
    );
    assert!(
        messages("ExtensionFieldRead")
            .contains(&"calls unsupported Record.Ext Note (requires BC semantics)"),
        "{:?}",
        messages("ExtensionFieldRead")
    );
}

/// The same rule holds for a codeunit or interface variable. `X.DoWork;`
/// runs as a call, so the router gives it the decision and reason
/// `X.DoWork();` gets. A codeunit the workspace does not declare, a method a
/// workspace codeunit lacks and any method of an interface go to live BC with
/// either spelling. A method a stub catalog answers and a workspace method
/// stay local with either spelling.
#[test]
fn a_codeunit_or_interface_method_without_parentheses_routes_as_the_call_with_them() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/BareHelper.Codeunit.al"),
        r#"codeunit 50992 "Bare Helper"
{
    procedure Ping()
    begin
    end;
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/BareShape.Interface.al"),
        r#"interface "Bare Shape"
{
    procedure Area()
}"#
        .to_string(),
    );
    let cases = [
        (
            "Undeclared",
            "X: Codeunit \"Some Base App Codeunit\";",
            "X.DoWork",
        ),
        ("MissingMethod", "H: Codeunit \"Bare Helper\";", "H.Pong"),
        (
            "StubMethod",
            "V: Codeunit \"Library - Variable Storage\";",
            "V.AssertEmpty",
        ),
        ("WorkspaceMethod", "H: Codeunit \"Bare Helper\";", "H.Ping"),
        ("InterfaceMethod", "S: Interface \"Bare Shape\";", "S.Area"),
    ];
    for (index, (name, decl, call)) in cases.iter().enumerate() {
        for (suffix, parens, body) in [
            ("With", 51000, format!("{call}();")),
            ("Without", 51100, format!("{call};")),
        ] {
            let id = parens + index;
            workspace.file_index.add_file(
                std::path::PathBuf::from(format!("/tmp/{name}{suffix}.Codeunit.al")),
                format!(
                    r#"codeunit {id} "{name}{suffix}"
{{
Subtype = Test;
[Test]
procedure {name}{suffix}()
var {decl}
begin
    {body}
end;
}}"#
                ),
            );
        }
    }
    let results = classify_all(&workspace).unwrap();
    let result = |name: &str| {
        results
            .iter()
            .find(|result| result.method_name == name)
            .unwrap_or_else(|| panic!("no classification for {name}"))
    };
    let messages = |name: &str| -> Vec<&str> {
        result(name)
            .reasons
            .iter()
            .map(|reason| reason.message.as_str())
            .collect()
    };

    for (name, _, call) in cases {
        let with = format!("{name}With");
        let without = format!("{name}Without");
        assert_eq!(
            result(&without).decision,
            result(&with).decision,
            "{call}: {:?} against {:?}",
            messages(&without),
            messages(&with)
        );
        assert_eq!(
            messages(&without),
            messages(&with),
            "{call}: the reasons differ with and without parentheses"
        );
    }

    let live = |name: &str, needle: &str| {
        for suffix in ["With", "Without"] {
            let name = format!("{name}{suffix}");
            assert_eq!(result(&name).decision, RoutingDecision::LiveBc, "{name}");
            assert!(
                messages(&name)
                    .iter()
                    .any(|message| message.contains(needle)),
                "{name}: {:?}",
                messages(&name)
            );
        }
    };
    live(
        "Undeclared",
        "calls Codeunit 'Some Base App Codeunit'.DoWork without an executable workspace body or native stub",
    );
    live(
        "MissingMethod",
        "calls Codeunit 'Bare Helper'.Pong without an executable workspace body or native stub",
    );
    live(
        "InterfaceMethod",
        "calls S.Area on type 'Interface' outside the verified local runtime capability set",
    );
    for name in ["StubMethod", "WorkspaceMethod"] {
        for suffix in ["With", "Without"] {
            let name = format!("{name}{suffix}");
            assert_eq!(result(&name).decision, RoutingDecision::Interp, "{name}");
            assert!(messages(&name).is_empty(), "{name}: {:?}", messages(&name));
        }
    }
}

/// `InitValue` is applied locally only when the literal reader can read it.
/// A literal such as `7` stays local. Any other expression sends the test to
/// live BC, and the reason names the field.
#[test]
fn init_value_the_local_runtime_cannot_read_routes_to_live_bc() {
    let classify = |init_value: &str| {
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/InitValueRouter.Table.al"),
            format!(
                r#"table 50100 T
{{
    fields
    {{
        field(1; No; Code[20]) {{ }}
        field(2; Quantity; Integer) {{ InitValue = {init_value}; }}
    }}
    keys
    {{
        key(PK; No) {{ }}
    }}
}}"#
            ),
        );
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/InitValueRouter.Codeunit.al"),
            r#"codeunit 50180 "InitValue Router Tests"
{
Subtype = Test;
[Test]
procedure InitsRow()
var R: Record T;
begin
    R.Init();
end;
}"#
            .to_string(),
        );
        classify_all(&workspace).unwrap()
    };

    let literal = classify("7");
    let inits = literal
        .iter()
        .find(|result| result.method_name == "InitsRow")
        .expect("InitsRow classification");
    assert_eq!(
        inits.decision,
        RoutingDecision::InterpRecord,
        "{:?}",
        inits.reasons
    );

    let computed = classify("1 + 1");
    let inits = computed
        .iter()
        .find(|result| result.method_name == "InitsRow")
        .expect("InitsRow classification");
    assert_eq!(
        inits.decision,
        RoutingDecision::LiveBc,
        "{:?}",
        inits.reasons
    );
    assert!(
        inits.reasons.iter().any(|reason| reason
            .message
            .contains("field 'Quantity' has an InitValue the local runtime cannot read")),
        "{:?}",
        inits.reasons
    );
}

/// `AutoIncrement` numbers rows on insert, which the local runtime does not
/// model, so a test that inserts into the table goes to live BC. The reason
/// names the field. `AutoIncrement = false` changes nothing and stays local.
#[test]
fn auto_increment_field_routes_to_live_bc() {
    let classify = |auto_increment: &str| {
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/AutoIncRouter.Table.al"),
            format!(
                r#"table 50101 E
{{
    fields
    {{
        field(1; EntryNo; Integer) {{ AutoIncrement = {auto_increment}; }}
    }}
    keys
    {{
        key(PK; EntryNo) {{ }}
    }}
}}"#
            ),
        );
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/AutoIncRouter.Codeunit.al"),
            r#"codeunit 50181 "AutoIncrement Router Tests"
{
Subtype = Test;
[Test]
procedure InsertsRow()
var R: Record E;
begin
    R.Insert();
end;
}"#
            .to_string(),
        );
        classify_all(&workspace).unwrap()
    };

    let numbered = classify("true");
    let inserts = numbered
        .iter()
        .find(|result| result.method_name == "InsertsRow")
        .expect("InsertsRow classification");
    assert_eq!(
        inserts.decision,
        RoutingDecision::LiveBc,
        "{:?}",
        inserts.reasons
    );
    assert!(
        inserts.reasons.iter().any(|reason| reason.message.contains(
            "field 'EntryNo' uses AutoIncrement, which the local runtime does not model"
        )),
        "{:?}",
        inserts.reasons
    );

    let plain = classify("false");
    let inserts = plain
        .iter()
        .find(|result| result.method_name == "InsertsRow")
        .expect("InsertsRow classification");
    assert_eq!(
        inserts.decision,
        RoutingDecision::InterpRecord,
        "{:?}",
        inserts.reasons
    );
}

/// A codeunit's object-level `var` section is visible to every procedure, so a
/// test that reads a global routes the codeunit's record use to LiveBc.
#[test]
fn object_global_record_routes_to_live_bc() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/GlobalTests.Codeunit.al"),
        r#"codeunit 50150 T
{
Subtype = Test;
var
    Cust: Record Customer;

[Test]
procedure UsesGlobal()
begin
    Cust.Init();
end;
}
"#
        .to_string(),
    );

    let classified = classify_all(&workspace).unwrap();
    let uses_global = classified
        .iter()
        .find(|result| result.method_name == "UsesGlobal")
        .expect("UsesGlobal classification");
    assert_eq!(
        uses_global.decision,
        RoutingDecision::LiveBc,
        "{:?}",
        uses_global.reasons
    );
    assert!(
        uses_global
            .reasons
            .iter()
            .any(|reason| reason.message.contains("Customer")),
        "{:?}",
        uses_global.reasons
    );
}

/// The local runtime does not calculate FlowFields on Find and Next, so a test
/// that calls SetAutoCalcFields runs on Business Central. The rule rests on
/// `supports_record_method` leaving the method out.
#[test]
fn set_auto_calc_fields_routes_to_live_bc() {
    let workspace = Workspace::new();
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/AutoHead.Table.al"),
        r#"table 50990 "Auto Head"
{
    fields
    {
        field(1; Code; Code[20]) { }
        field(2; Balance; Decimal) { FieldClass = FlowField; CalcFormula = count("Auto Head"); }
    }
    keys
    {
        key(PK; Code) { }
    }
}"#
        .to_string(),
    );
    workspace.file_index.add_file(
        std::path::PathBuf::from("/tmp/AutoTest.Codeunit.al"),
        r#"codeunit 50991 "Auto Test"
{
Subtype = Test;
[Test]
procedure AutoCalc()
var R: Record "Auto Head";
begin
    R.SetAutoCalcFields(Balance);
    R.FindFirst();
end;
}"#
        .to_string(),
    );
    let results = classify_all(&workspace).unwrap();
    let result = results
        .iter()
        .find(|result| result.method_name == "AutoCalc")
        .expect("AutoCalc is classified");
    assert_eq!(
        result.decision,
        RoutingDecision::LiveBc,
        "{:?}",
        result.reasons
    );
    assert!(
        result.reasons.iter().any(|reason| reason.message
            == "calls unsupported Record.SetAutoCalcFields (requires BC semantics)"),
        "{:?}",
        result.reasons
    );
}

/// The compiler reads `"über"` as a call of `"Über"`, so the test runs locally
/// and the work of the called procedure counts.
#[test]
fn a_call_in_another_letter_case_outside_ascii_reaches_the_procedure() {
    let route = |body: &str| {
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/Test.Codeunit.al"),
            format!(
                "codeunit 50150 T\n{{\nSubtype = Test;\n[Test]\nprocedure First()\nbegin\n    \
                 \"über\"();\nend;\n\nlocal procedure \"Über\"()\nbegin\n    {body}\nend;\n}}\n"
            ),
        );
        classify_all(&workspace).unwrap().remove(0).decision
    };
    assert_eq!(route("Error('x');"), RoutingDecision::Interp);
    assert_eq!(route("Commit();"), RoutingDecision::LiveBc);
}

/// A name without an argument list is a call when the object declares a
/// procedure of that name, also one named like a builtin. A variable of the
/// name hides the procedure.
#[test]
fn a_call_without_parentheses_routes_as_the_call_with_them() {
    let classify = |test: &str, helper: &str| {
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            std::path::PathBuf::from("/tmp/Implicit.Codeunit.al"),
            format!(
                r#"codeunit 50151 "Implicit Calls"
{{
Subtype = Test;
[Test]
procedure First()
{test}
end;

{helper}
}}"#
            ),
        );
        classify_all(&workspace).unwrap().remove(0)
    };
    let helper = |body: &str| format!("local procedure Helper(): Integer\nbegin\n{body}\nend;");
    for (test, body, expected) in [
        ("begin Helper; end;", "Commit();", RoutingDecision::LiveBc),
        ("begin Helper(); end;", "Commit();", RoutingDecision::LiveBc),
        (
            "var N: Integer; begin N := Helper; end;",
            "Commit();",
            RoutingDecision::LiveBc,
        ),
        (
            "begin if Helper <> 42 then Error('x'); end;",
            "exit(42);",
            RoutingDecision::Interp,
        ),
        (
            "var N: Integer; Helper: Integer; begin N := Helper; end;",
            "Commit();",
            RoutingDecision::Interp,
        ),
    ] {
        let result = classify(test.trim_end_matches(" end;"), &helper(body));
        assert_eq!(result.decision, expected, "{test} {:?}", result.reasons);
    }
    for test in ["Commit;", "Commit();", "Message('x', 1);"] {
        let name = if test.starts_with("Commit") {
            "Commit()"
        } else {
            "Message(A: Text; B: Integer)"
        };
        let result = classify(
            &format!("begin {test}"),
            &format!("local procedure {name}\nbegin\nend;"),
        );
        assert_eq!(
            result.decision,
            RoutingDecision::Interp,
            "{test} {:?}",
            result.reasons
        );
    }
    for (test, expected) in [
        ("N := StrLen(Helper[1]);", RoutingDecision::LiveBc),
        ("this.Helper;", RoutingDecision::Interp),
        ("this.Missing;", RoutingDecision::LiveBc),
    ] {
        let result = classify(
            &format!("var N: Integer; begin {test}"),
            &helper("exit(1);"),
        );
        assert_eq!(result.decision, expected, "{test} {:?}", result.reasons);
    }
}

/// An unchanged run must not copy all the unrelated source texts again.
/// Compare the entire route, including reason order and locations, to a
/// fresh workspace after each edit.
#[test]
fn warm_routing_matches_a_fresh_workspace_across_edits() {
    let workspace = Workspace::new();
    let helper = "codeunit 50100 Helper { procedure Work() begin end; procedure Save() begin Commit(); end; }";
    let test = "codeunit 50101 Checks { Subtype = Test; [Test] procedure CheckIt() var H: Codeunit Helper; begin H.Work(); end; }";
    let mut files = vec![
        ("Helper.al".to_string(), helper.to_string()),
        ("Checks.al".to_string(), test.to_string()),
    ];
    for id in 50102..50132 {
        files.push((format!("C{id}.al"), format!("codeunit {id} C{id} {{ }}")));
    }
    let fill = |ws: &Workspace, files: &[(String, String)]| {
        for (name, text) in files {
            ws.file_index.add_file(
                std::env::temp_dir().join("routing-fixture").join(name),
                text.clone(),
            );
        }
    };
    fill(&workspace, &files);
    let first = classify_all(&workspace).unwrap();
    assert_eq!(first[0].decision, RoutingDecision::Interp);
    let before = workspace.file_index.text_copies();
    assert_eq!(classify_all(&workspace).unwrap(), first);
    let copies = workspace.file_index.text_copies() - before;
    assert!(
        copies < 10,
        "warm classification copied {copies} source texts"
    );

    for (index, source, expected) in [
        (
            2,
            format!("{} // unrelated", files[2].1),
            RoutingDecision::Interp,
        ),
        (
            1,
            test.replace("H.Work()", "H.Save()"),
            RoutingDecision::LiveBc,
        ),
        (0, helper.replace("Commit();", ""), RoutingDecision::Interp),
        (
            1,
            test.replace("[Test]", "[Test] [HandlerFunctions('Missing')]"),
            RoutingDecision::LiveBc,
        ),
        (
            1,
            test.replace("CheckIt", "Renamed"),
            RoutingDecision::Interp,
        ),
    ] {
        files[index].1 = source;
        let (name, text) = &files[index];
        let path = std::env::temp_dir().join("routing-fixture").join(name);
        al_workspace::on_document_change(
            &workspace,
            &url::Url::from_file_path(path).unwrap(),
            text,
        );
        let cold = Workspace::new();
        fill(&cold, &files);
        let fresh = classify_all(&cold).unwrap();
        assert_eq!(fresh[0].decision, expected, "{text}: {fresh:?}");
        assert_eq!(classify_all(&workspace).unwrap(), fresh);
        assert_eq!(classify_all(&workspace).unwrap(), fresh);
    }
}

/// Edits to an event publisher or subscriber change which tests reach a
/// subscriber body. The warm routing after each edit must equal the routing
/// of a fresh workspace holding the same sources.
#[test]
fn warm_routing_matches_a_fresh_workspace_across_event_edits() {
    let workspace = Workspace::new();
    let publisher = "codeunit 50170 Publisher { procedure Post(var Total: Integer) begin OnBeforePost(Total); end; [IntegrationEvent(false, false)] local procedure OnBeforePost(var Total: Integer) begin end; [IntegrationEvent(false, false)] local procedure OnAfterPost(var Total: Integer) begin end; }";
    let subscriber = "codeunit 50171 Subscriber { [EventSubscriber(ObjectType::Codeunit, Codeunit::Publisher, 'OnBeforePost', '', false, false)] local procedure AddTen(var Total: Integer) begin Total += 10; end; }";
    let test = "codeunit 50172 PubTests { Subtype = Test; [Test] procedure SubscriberAdds() var P: Codeunit Publisher; Total: Integer; begin P.Post(Total); end; }";
    let mut files = vec![
        ("Pub.al".to_string(), publisher.to_string()),
        ("Sub.al".to_string(), subscriber.to_string()),
        ("PubTests.al".to_string(), test.to_string()),
    ];
    for id in 50173..50190 {
        files.push((format!("C{id}.al"), format!("codeunit {id} C{id} {{ }}")));
    }
    let root = std::env::temp_dir().join("routing-event-fixture");
    let fill = |ws: &Workspace, files: &[(String, String)]| {
        for (name, text) in files {
            ws.file_index.add_file(root.join(name), text.clone());
        }
    };
    fill(&workspace, &files);
    assert_eq!(
        classify_all(&workspace).unwrap()[0].decision,
        RoutingDecision::Interp
    );

    let committing = subscriber.replace("Total += 10;", "Commit();");
    for (index, source, expected) in [
        // A subscriber body edit promotes the test.
        (1, committing.clone(), RoutingDecision::LiveBc),
        // The subscriber moves to an event the test does not raise.
        (
            1,
            committing.replace("'OnBeforePost'", "'OnAfterPost'"),
            RoutingDecision::Interp,
        ),
        // The publisher now raises the event the subscriber listens to.
        (
            0,
            publisher.replace("OnBeforePost(Total); end;", "OnAfterPost(Total); end;"),
            RoutingDecision::LiveBc,
        ),
        // The publisher stops raising any event.
        (
            0,
            publisher.replace("OnBeforePost(Total); end;", "end;"),
            RoutingDecision::Interp,
        ),
        // The publisher raises the event again.
        (
            0,
            publisher.replace("OnBeforePost(Total); end;", "OnAfterPost(Total); end;"),
            RoutingDecision::LiveBc,
        ),
        // The subscriber listens to an object that does not exist.
        (
            1,
            committing
                .replace("'OnBeforePost'", "'OnAfterPost'")
                .replace("Codeunit::Publisher", "Codeunit::C50173"),
            RoutingDecision::Interp,
        ),
    ] {
        files[index].1 = source;
        let (name, text) = &files[index];
        al_workspace::on_document_change(
            &workspace,
            &url::Url::from_file_path(root.join(name)).unwrap(),
            text,
        );
        let cold = Workspace::new();
        fill(&cold, &files);
        let fresh = classify_all(&cold).unwrap();
        assert_eq!(fresh[0].decision, expected, "{text}: {fresh:?}");
        assert_eq!(classify_all(&workspace).unwrap(), fresh, "after {text}");
        assert_eq!(
            classify_all(&workspace).unwrap(),
            fresh,
            "again after {text}"
        );
    }
}
