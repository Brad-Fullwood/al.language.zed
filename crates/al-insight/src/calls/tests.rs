use super::*;
use al_source::file_index::FileIndex;
use al_symbols::{AttributeSymbol, MethodSymbol, ObjectKind, SymbolEntry, SymbolIndex};

fn indexed_codeunit(path: &str) -> (FileIndex, PathBuf) {
    let index = FileIndex::new();
    let path = PathBuf::from(path);
    index.add_file(
        path.clone(),
        r#"codeunit 50100 "Indexed"
{
procedure Run()
begin
    Helper();
end;

local procedure Helper()
begin
end;
}"#
        .to_string(),
    );
    (index, path)
}

#[test]
fn workspace_node_registration_rejects_invalid_indexed_object_kind() {
    let (index, path) = indexed_codeunit("/workspace/InvalidKind.al");
    index.object_infos.get_mut(&path).unwrap()[0].kind = "unknown-object".to_string();

    let error = register_workspace_nodes(&index, &SymbolIndex::new(), &mut InsightGraph::new())
        .unwrap_err();
    assert!(
        matches!(error, SourceGraphError::InvalidObjectKind { .. }),
        "{error}"
    );
}

#[test]
fn workspace_node_registration_rejects_missing_and_out_of_range_ids() {
    let (missing_index, missing_path) = indexed_codeunit("/workspace/MissingId.al");
    missing_index.object_infos.get_mut(&missing_path).unwrap()[0].id = None;
    let missing_error = register_workspace_nodes(
        &missing_index,
        &SymbolIndex::new(),
        &mut InsightGraph::new(),
    )
    .unwrap_err();
    assert!(
        matches!(missing_error, SourceGraphError::MissingObjectId { .. }),
        "{missing_error}"
    );

    let (large_index, large_path) = indexed_codeunit("/workspace/LargeId.al");
    large_index.object_infos.get_mut(&large_path).unwrap()[0].id = Some(i64::from(i32::MAX) + 1);
    let large_error =
        register_workspace_nodes(&large_index, &SymbolIndex::new(), &mut InsightGraph::new())
            .unwrap_err();
    assert!(
        matches!(large_error, SourceGraphError::ObjectIdOutOfRange { .. }),
        "{large_error}"
    );
}

#[test]
fn workspace_node_registration_rejects_missing_cached_parse() {
    let (index, indexed_path) = indexed_codeunit("/workspace/Indexed.al");
    let infos = index.object_infos.get(&indexed_path).unwrap().clone();
    index.object_infos.clear();
    index
        .object_infos
        .insert(PathBuf::from("/workspace/MissingTree.al"), infos);

    let error = register_workspace_nodes(&index, &SymbolIndex::new(), &mut InsightGraph::new())
        .unwrap_err();
    assert!(
        matches!(error, SourceGraphError::MissingCachedParse { .. }),
        "{error}"
    );
}

#[test]
fn call_edge_population_rejects_unregistered_callable_nodes() {
    let (index, _) = indexed_codeunit("/workspace/Unregistered.al");
    let insight = InsightGraph::new();
    let mut call_graph = CallGraph::build_from_insight(&insight);

    let error =
        populate_workspace_call_edges(&index, &SymbolIndex::new(), &insight, &mut call_graph)
            .unwrap_err();
    assert!(
        matches!(error, SourceGraphError::MissingCallableNode { .. }),
        "{error}"
    );
}

#[test]
fn internal_source_method_stays_available_to_its_app() {
    let source = "codeunit 50101 Batch { InTeRnAl procedure RunBatch() begin end; }";
    let result = al_syntax::AlParser::parse_quick(source);
    let methods = extract_methods_from_tree(result.tree.root_node(), source.as_bytes());
    assert_eq!(methods.len(), 1);
    assert!(methods[0].is_internal && !methods[0].is_local);
}

#[test]
fn extract_methods_captures_preceding_sibling_attributes() {
    let source = r#"codeunit 50101 "Test Event Publisher"
{
[IntegrationEvent(false, false)]
procedure OnBeforeProcess(var InputValue: Text; var IsHandled: Boolean)
begin
end;

[EventSubscriber(ObjectType::Codeunit, Codeunit::"Sales-Post", 'OnAfterPost', '', false, false)]
local procedure HandlePost()
begin
end;
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);
    let methods = extract_methods_from_tree(result.tree.root_node(), source.as_bytes());

    let publisher = methods
        .iter()
        .find(|m| m.name == "OnBeforeProcess")
        .expect("OnBeforeProcess method must be extracted");
    assert!(
        publisher
            .attributes
            .iter()
            .any(|a| a.name.eq_ignore_ascii_case("IntegrationEvent")),
        "must capture the [IntegrationEvent] attribute (preceding sibling); got: {:?}",
        publisher.attributes
    );

    let subscriber = methods
        .iter()
        .find(|m| m.name == "HandlePost")
        .expect("HandlePost method must be extracted");
    assert!(
        subscriber
            .attributes
            .iter()
            .any(|a| a.name.eq_ignore_ascii_case("EventSubscriber")),
        "must capture the [EventSubscriber] attribute; got: {:?}",
        subscriber.attributes
    );
}

#[test]
fn workspace_enrichment_extracts_table_fields() {
    let source = r#"table 50100 "Test Customer"
{
fields
{
    field(1; "No."; Code[20])
    {
        Caption = 'No.';
    }
    field(2; Name; Text[100])
    {
    }
}
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);
    let fields = extract_fields_from_tree(result.tree.root_node(), source.as_bytes());
    assert_eq!(fields.len(), 2, "both fields must be extracted: {fields:?}");
    assert_eq!(fields[0].id, 1);
    assert_eq!(fields[0].name, "No.");
    assert_eq!(fields[0].type_name, "Code[20]");
    assert_eq!(fields[1].id, 2);
    assert_eq!(fields[1].name, "Name");
    assert_eq!(fields[1].type_name, "Text[100]");
}

#[test]
fn workspace_enrichment_keeps_field_calc_formula_and_table_relation() {
    let source = r#"tableextension 50100 "Ext" extends "Header"
{
    fields
    {
        field(50100; Changes; Integer)
        {
            FieldClass = FlowField;
            CalcFormula = count("Change Log" where(DocumentType = const("Sales Order"), DocumentNo = field("Document No.")));
        }
        field(50101; Ref; Code[20])
        {
            TableRelation = Customer."No.";
        }
    }
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);
    let fields = extract_fields_from_tree(result.tree.root_node(), source.as_bytes());
    let prop = |f: usize, n: &str| {
        fields[f]
            .properties
            .iter()
            .find(|p| p.name == n)
            .map(|p| p.value.clone())
    };
    assert_eq!(
        prop(0, "CalcFormula").as_deref(),
        Some(
            r#"count("Change Log" where(DocumentType = const("Sales Order"), DocumentNo = field("Document No.")))"#
        )
    );
    assert_eq!(
        prop(1, "TableRelation").as_deref(),
        Some(r#"Customer."No.""#)
    );
}

#[test]
fn extends_target_extracted_from_extension_header() {
    let source = r#"tableextension 50100 "Test Customer Ext" extends "Test Customer"
{
fields
{
    field(50100; "Custom Field"; Text[50])
    {
    }
}
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);
    let target = info_extends_from_tree(result.tree.root_node(), source.as_bytes());
    assert_eq!(
        target.as_deref(),
        Some("Test Customer"),
        "extends target must be extracted from the object header"
    );
}

fn make_codeunit(id: i32, name: &str, methods: Vec<MethodSymbol>) -> SymbolEntry {
    SymbolEntry {
        kind: ObjectKind::Codeunit,
        id,
        name: name.to_string(),
        package: "TestPkg".to_string(),
        methods,
        ..Default::default()
    }
}

fn make_table(id: i32, name: &str, methods: Vec<MethodSymbol>) -> SymbolEntry {
    SymbolEntry {
        kind: ObjectKind::Table,
        id,
        name: name.to_string(),
        package: "TestPkg".to_string(),
        methods,
        ..Default::default()
    }
}

fn integration_event(name: &str) -> MethodSymbol {
    MethodSymbol {
        name: name.to_string(),
        parameters: vec![],
        return_type: None,
        is_local: false,
        is_internal: false,
        is_protected: false,
        attributes: vec![AttributeSymbol {
            name: "IntegrationEvent".to_string(),
            arguments: vec!["false".to_string(), "false".to_string()],
        }],
    }
}

fn regular_method(name: &str) -> MethodSymbol {
    MethodSymbol {
        name: name.to_string(),
        parameters: vec![],
        return_type: None,
        is_local: false,
        is_internal: false,
        is_protected: false,
        attributes: vec![],
    }
}

#[test]
fn extract_var_types_from_procedure() {
    let source = r#"codeunit 50100 "Test CU"
{
procedure DoWork()
var
    Cust: Record "Customer";
    SalesHdr: Record "Sales Header";
    Counter: Integer;
begin
end;
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);
    let types = extract_procedure_var_types(&result.tree, source, "DoWork");

    assert!(types.contains_key("cust"), "Should find 'cust' variable");
    assert_eq!(types.get("cust").map(|s| s.as_str()), Some("Customer"));

    assert!(
        types.contains_key("saleshdr"),
        "Should find 'saleshdr' variable"
    );
    assert_eq!(
        types.get("saleshdr").map(|s| s.as_str()),
        Some("Sales Header")
    );

    assert!(
        !types.contains_key("counter"),
        "Integer vars should not appear"
    );
}

/// Base Application 28.3 declares 1,155 variables by their full name.
#[test]
fn a_variable_type_with_a_namespace_or_in_an_array_keeps_its_object() {
    let source = r#"codeunit 50100 Test
{
    procedure DoWork(var Header: Record Microsoft.Sales.Document."Sales Header" temporary)
    var
        Items: array[5] of Record Microsoft.Inventory.Item.Item;
        Lines: array[2] of Record "Sales Line" temporary;
        Post: Codeunit Microsoft.Sales.Posting."Sales-Post";
        Names: array[3] of Text[50];
    begin
    end;
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);
    let sorted = |types: HashMap<String, String>| {
        let mut types: Vec<_> = types.into_iter().collect();
        types.sort();
        types
    };
    let pair = |name: &str, object: &str| (name.to_string(), object.to_string());
    assert_eq!(
        sorted(extract_procedure_var_types(&result.tree, source, "DoWork")),
        [
            pair("header", "Sales Header"),
            pair("items", "Item"),
            pair("lines", "Sales Line"),
        ]
    );
    assert_eq!(
        sorted(extract_procedure_object_var_types(
            &result.tree,
            source,
            "DoWork"
        )),
        [pair("post", "Sales-Post")]
    );
}

#[test]
fn extract_object_var_types_finds_codeunit_and_page_and_report_vars() {
    let source = r#"codeunit 50100 "Test CU"
{
procedure DoWork()
var
    SalesPost: Codeunit "Sales-Post";
    MyPage: Page "Customer List";
    Rep: Report "Sales Order";
    Counter: Integer;
    Cust: Record "Customer";
begin
end;
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);
    let types = extract_procedure_object_var_types(&result.tree, source, "DoWork");

    assert_eq!(
        types.get("salespost").map(|s| s.as_str()),
        Some("Sales-Post")
    );
    assert_eq!(
        types.get("mypage").map(|s| s.as_str()),
        Some("Customer List")
    );
    assert_eq!(types.get("rep").map(|s| s.as_str()), Some("Sales Order"));
    // Integer not an object kind — excluded.
    assert!(!types.contains_key("counter"));
    // Record is intentionally NOT here (use extract_procedure_var_types
    // for that — the trigger path handles record method calls separately).
    assert!(!types.contains_key("cust"));
}

#[test]
fn extract_object_var_types_picks_up_parameters() {
    // Codeunit-typed parameters should be captured too — calling
    // `SalesPostParam.Method()` inside the body needs the same lookup.
    let source = r#"codeunit 50100 "Test CU"
{
procedure DoWork(SalesPostParam: Codeunit "Sales-Post"; var Cust: Record "Customer")
begin
end;
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);
    let types = extract_procedure_object_var_types(&result.tree, source, "DoWork");
    assert_eq!(
        types.get("salespostparam").map(|s| s.as_str()),
        Some("Sales-Post")
    );
    // Record param not captured here (separate path).
    assert!(!types.contains_key("cust"));
}

#[test]
fn extract_var_types_returns_empty_for_unknown_procedure() {
    let source = r#"codeunit 50100 "Test CU"
{
procedure DoWork()
var
    Cust: Record "Customer";
begin
end;
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);
    let types = extract_procedure_var_types(&result.tree, source, "NonExistentProc");
    assert!(types.is_empty());
}

#[test]
fn extract_call_sites_from_procedure() {
    let source = r#"codeunit 50100 "Test CU"
{
procedure DoWork()
var
    Cust: Record "Customer";
    SalesPost: Codeunit "Sales-Post";
begin
    SalesPost.Post();
    Cust.Insert(true);
    Cust.Modify();
    Cust.Delete(false);
    DoSomething();
end;
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);
    let sites = extract_call_sites(&result.tree, source, "DoWork");

    assert!(!sites.is_empty(), "Should find call sites");

    let bare_calls: Vec<_> = sites
        .iter()
        .filter_map(|s| {
            if let CallSite::BareCall { name } = s {
                Some(name.as_str())
            } else {
                None
            }
        })
        .collect();
    assert!(
        bare_calls
            .iter()
            .any(|&n| n.eq_ignore_ascii_case("DoSomething")),
        "Should find DoSomething() bare call"
    );

    let record_ops: Vec<_> = sites
        .iter()
        .filter_map(|s| {
            if let CallSite::RecordOp {
                variable,
                op,
                run_trigger,
            } = s
            {
                Some((variable.as_str(), *op, *run_trigger))
            } else {
                None
            }
        })
        .collect();

    assert!(
        record_ops
            .iter()
            .any(|(v, op, rt)| v.eq_ignore_ascii_case("Cust") && *op == RecordOp::Insert && *rt),
        "Should find Cust.Insert(true)"
    );
    assert!(
        record_ops
            .iter()
            .any(|(v, op, _rt)| v.eq_ignore_ascii_case("Cust") && *op == RecordOp::Modify),
        "Should find Cust.Modify()"
    );
    assert!(
        record_ops
            .iter()
            .any(|(v, op, rt)| v.eq_ignore_ascii_case("Cust") && *op == RecordOp::Delete && !*rt),
        "Should find Cust.Delete(false) with run_trigger=false"
    );

    let member_calls: Vec<_> = sites
        .iter()
        .filter_map(|s| {
            if let CallSite::MemberCall { object, method } = s {
                Some((object.as_str(), method.as_str()))
            } else {
                None
            }
        })
        .collect();
    assert!(
        member_calls
            .iter()
            .any(|(o, m)| o.eq_ignore_ascii_case("SalesPost") && m.eq_ignore_ascii_case("Post")),
        "Should find SalesPost.Post() member call"
    );
}

#[test]
fn populate_call_edges_for_file() {
    let source = r#"codeunit 50100 "My CU"
{
procedure DoPost()
var
    Cust: Record "Customer";
begin
    Cust.Insert(true);
    CheckHeader();
end;

procedure CheckHeader()
begin
end;
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);

    let index = SymbolIndex::new();
    index.add_entries(&[
        make_codeunit(
            50100,
            "My CU",
            vec![regular_method("DoPost"), regular_method("CheckHeader")],
        ),
        make_table(
            18,
            "Customer",
            vec![
                integration_event("OnBeforeInsertEvent"),
                integration_event("OnAfterInsertEvent"),
            ],
        ),
    ]);

    let mut insight = InsightGraph::new();
    insight.build_from_index(&index);
    let mut call_graph = CallGraph::build_from_insight(&insight);

    populate_call_edges_for_procedure(
        &result.tree,
        source,
        ObjectKind::Codeunit,
        "My CU",
        "DoPost",
        &index,
        &insight,
        &mut call_graph,
    );

    let caller_key = NodeKey::Procedure(
        ObjectKind::Codeunit,
        "my cu".to_string(),
        "dopost".to_string(),
    );
    let caller_id =
        CallGraph::node_id_for(&insight, &caller_key).expect("caller node should exist");

    let callees = call_graph.callees_of(caller_id);
    assert!(!callees.is_empty(), "DoPost should have outgoing edges");

    let direct_calls: Vec<_> = callees
        .iter()
        .filter(|e| e.kind == super::super::index::EdgeKind::DirectCall)
        .collect();
    assert!(
        !direct_calls.is_empty(),
        "Should have at least one direct call (CheckHeader)"
    );

    let triggers: Vec<_> = callees
        .iter()
        .filter(|e| e.kind == super::super::index::EdgeKind::RecordTrigger)
        .collect();
    assert!(
        !triggers.is_empty(),
        "Should have RecordTrigger edges from Cust.Insert(true)"
    );
}

/// BC raises OnBefore/OnAfterModifyEvent for `Modify()` too; `RunTrigger`
/// decides only whether the table's OnModify code runs. The graph linked
/// the events for `Modify(true)` alone, so test coverage credited a
/// subscriber to one of the two tests that reach it.
#[test]
fn a_record_op_without_run_trigger_still_raises_the_table_events() {
    let source = r#"codeunit 50100 "My CU"
{
procedure Clear()
var
    Cust: Record Customer;
begin
    Cust.Modify();
end;
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);
    let index = SymbolIndex::new();
    index.add_entries(&[
        make_codeunit(50100, "My CU", vec![regular_method("Clear")]),
        make_table(
            18,
            "Customer",
            vec![
                integration_event("OnBeforeModifyEvent"),
                integration_event("OnAfterModifyEvent"),
            ],
        ),
    ]);
    let mut insight = InsightGraph::new();
    insight.build_from_index(&index);
    let mut call_graph = CallGraph::build_from_insight(&insight);
    populate_call_edges_for_procedure(
        &result.tree,
        source,
        ObjectKind::Codeunit,
        "My CU",
        "Clear",
        &index,
        &insight,
        &mut call_graph,
    );
    let caller = CallGraph::node_id_for(
        &insight,
        &NodeKey::Procedure(ObjectKind::Codeunit, "my cu".into(), "clear".into()),
    )
    .expect("caller node");
    let triggers = call_graph
        .callees_of(caller)
        .iter()
        .filter(|e| e.kind == super::super::index::EdgeKind::RecordTrigger)
        .count();
    assert_eq!(triggers, 2, "OnBefore and OnAfterModifyEvent");
}

#[test]
fn multi_name_record_declaration_records_each_name() {
    let source = r#"codeunit 50100 "My CU"
{
procedure Run()
var
    A, B: Record Customer;
begin
end;
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);
    let types = extract_procedure_var_types(&result.tree, source, "Run");

    assert_eq!(types.get("a").map(|s| s.as_str()), Some("Customer"));
    assert_eq!(types.get("b").map(|s| s.as_str()), Some("Customer"));
}

#[test]
fn multi_name_object_declaration_records_each_name() {
    let source = r#"codeunit 50100 "My CU"
{
procedure DoWork()
var
    A, B: Codeunit "Sales-Post";
begin
    B.Run();
end;
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);
    let types = extract_procedure_object_var_types(&result.tree, source, "DoWork");

    assert_eq!(types.get("a").map(|s| s.as_str()), Some("Sales-Post"));
    assert_eq!(types.get("b").map(|s| s.as_str()), Some("Sales-Post"));
}

#[test]
fn workspace_object_global_record_is_resolved() {
    let source = r#"codeunit 50100 C
{
var
    A, B: Record Customer;

procedure Run()
begin
    B.Modify();
end;
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);
    let index = SymbolIndex::new();
    index.add_entries(&[
        make_codeunit(50100, "C", vec![regular_method("Run")]),
        make_table(
            18,
            "Customer",
            vec![
                integration_event("OnBeforeModifyEvent"),
                integration_event("OnAfterModifyEvent"),
            ],
        ),
    ]);
    let mut insight = InsightGraph::new();
    insight.build_from_index(&index);
    let mut call_graph = CallGraph::build_from_insight(&insight);
    populate_call_edges_for_procedure(
        &result.tree,
        source,
        ObjectKind::Codeunit,
        "C",
        "Run",
        &index,
        &insight,
        &mut call_graph,
    );
    let caller = CallGraph::node_id_for(
        &insight,
        &NodeKey::Procedure(ObjectKind::Codeunit, "c".into(), "run".into()),
    )
    .expect("caller node");
    let reached: Vec<_> = call_graph
        .callees_of(caller)
        .iter()
        .filter(|e| e.kind == super::super::index::EdgeKind::RecordTrigger)
        .map(|e| e.to)
        .collect();
    for event in ["onbeforemodifyevent", "onaftermodifyevent"] {
        let node = CallGraph::node_id_for(
            &insight,
            &NodeKey::Event(ObjectKind::Table, "customer".into(), event.into()),
        )
        .expect("table event node");
        assert!(reached.contains(&node), "B.Modify() should reach {event}");
    }
}

#[test]
fn fanout_score_counts_calls() {
    let source = r#"codeunit 50100 "Test CU"
{
procedure DoThree()
var
    Obj: Codeunit "Other";
begin
    Obj.Method1();
    Obj.Method2();
    DoLocal();
end;

local procedure DoLocal()
begin
end;
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);
    let score = fanout_score(&result.tree);
    assert!(score >= 3, "Score should be at least 3 (found {score})");
}

#[test]
fn fanout_score_empty_codeunit() {
    let source = r#"codeunit 50100 "Empty CU" { }"#;
    let result = al_syntax::AlParser::parse_quick(source);
    let score = fanout_score(&result.tree);
    assert_eq!(score, 0, "Empty codeunit should have fanout score 0");
}

#[test]
fn workspace_subscriber_appears_in_event_trace() {
    let publisher = r#"codeunit 50100 "Trace Publisher"
{
[IntegrationEvent(false, false)]
local procedure OnAfterDoThing(var Done: Boolean)
begin
end;
}
"#;
    let subscriber = r#"codeunit 50101 "Trace Subscriber"
{
[EventSubscriber(ObjectType::Codeunit, Codeunit::"Trace Publisher", OnAfterDoThing, '', false, false)]
local procedure HandleDoThing(var Done: Boolean)
begin
end;
}
"#;
    let file_index = al_source::file_index::FileIndex::new();
    file_index.add_file(
        std::path::PathBuf::from("/ws/Publisher.Codeunit.al"),
        publisher.to_string(),
    );
    file_index.add_file(
        std::path::PathBuf::from("/ws/Subscriber.Codeunit.al"),
        subscriber.to_string(),
    );

    let symbols = SymbolIndex::new();
    let mut insight = InsightGraph::new();
    register_workspace_nodes(&file_index, &symbols, &mut insight).unwrap();

    let steps = crate::search::trace_event(&insight, None, "OnAfterDoThing", 10);
    assert!(
        steps
            .iter()
            .any(|s| s.edge_type == "origin" && s.object == "Trace Publisher"),
        "trace must find the publishing origin, got: {steps:?}"
    );
    assert!(
        steps.iter().any(|s| s.edge_type == "subscribes_to"
            && s.object == "Trace Subscriber"
            && s.name == "HandleDoThing"),
        "trace must descend to the workspace subscriber, got: {steps:?}"
    );
}

#[test]
fn implicit_table_event_subscriber_is_traceable() {
    let table = r#"table 50100 "Trace Table"
{
fields
{
    field(1; "No."; Code[20]) { }
}
}
"#;
    let subscriber = r#"codeunit 50102 "Table Event Subs"
{
[EventSubscriber(ObjectType::Table, Database::"Trace Table", OnAfterInsertEvent, '', false, false)]
local procedure OnAfterInsert(var Rec: Record "Trace Table"; RunTrigger: Boolean)
begin
end;
}
"#;
    let file_index = al_source::file_index::FileIndex::new();
    file_index.add_file(
        std::path::PathBuf::from("/ws/TraceTable.Table.al"),
        table.to_string(),
    );
    file_index.add_file(
        std::path::PathBuf::from("/ws/TableEventSubs.Codeunit.al"),
        subscriber.to_string(),
    );

    let symbols = SymbolIndex::new();
    let mut insight = InsightGraph::new();
    register_workspace_nodes(&file_index, &symbols, &mut insight).unwrap();

    let steps = crate::search::trace_event(&insight, None, "OnAfterInsertEvent", 10);
    assert!(
        steps
            .iter()
            .any(|s| s.edge_type == "subscribes_to" && s.object == "Table Event Subs"),
        "implicit table event must trace to its subscriber, got: {steps:?}"
    );
}

#[test]
fn register_workspace_nodes_detects_events_and_subscribers() {
    let source = r#"codeunit 50100 "Test Publisher"
{
[IntegrationEvent(false, false)]
procedure OnBeforeTest(var Handled: Boolean)
begin
end;

[EventSubscriber(ObjectType::Codeunit, Codeunit::"Sales-Post", 'OnAfterPost', '', false, false)]
procedure HandleAfterPost()
begin
end;

procedure NormalProcedure()
begin
end;
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);

    let _index = SymbolIndex::new();
    let mut insight = InsightGraph::new();

    let source_bytes = source.as_bytes();
    let obj_key = NodeKey::Object(ObjectKind::Codeunit, "test publisher".to_string());
    let obj_idx = insight.ensure_node(
        obj_key,
        InsightNode::Object {
            kind: ObjectKind::Codeunit,
            id: 50100,
            name: "Test Publisher".to_string(),
            package: "workspace".to_string(),
        },
    );

    register_procedures_from_tree(
        result.tree.root_node(),
        source_bytes,
        ObjectKind::Codeunit,
        "Test Publisher",
        obj_idx,
        &mut insight,
    );

    let event_key = NodeKey::Event(
        ObjectKind::Codeunit,
        "test publisher".to_string(),
        "onbeforetest".to_string(),
    );
    assert!(
        insight.get_node(&event_key).is_some(),
        "OnBeforeTest should be registered as an Event node"
    );

    let sub_key = NodeKey::Subscriber(
        ObjectKind::Codeunit,
        "test publisher".to_string(),
        "handleafterpost".to_string(),
    );
    assert!(
        insight.get_node(&sub_key).is_some(),
        "HandleAfterPost should be registered as a Subscriber node"
    );

    let proc_key = NodeKey::Procedure(
        ObjectKind::Codeunit,
        "test publisher".to_string(),
        "normalprocedure".to_string(),
    );
    assert!(
        insight.get_node(&proc_key).is_some(),
        "NormalProcedure should be registered as a Procedure node"
    );
}

#[test]
fn extract_attribute_args_basic() {
    let text = "[EventSubscriber(ObjectType::Codeunit, Codeunit::\"Sales-Post\", 'OnAfterPost', '', false, false)]";
    let args = extract_attribute_args(text);
    assert_eq!(args.len(), 6);
    assert_eq!(args[0], "ObjectType::Codeunit");
    assert_eq!(args[2], "'OnAfterPost'");
}

#[test]
fn clean_attr_arg_strips_prefix_and_quotes() {
    assert_eq!(
        al_syntax::clean_attr_arg("Codeunit::\"Sales-Post\""),
        "Sales-Post"
    );
    assert_eq!(al_syntax::clean_attr_arg("'OnAfterPost'"), "OnAfterPost");
    assert_eq!(al_syntax::clean_attr_arg("  \"My Object\"  "), "My Object");
}

#[test]
fn record_op_from_method_name() {
    assert_eq!(RecordOp::from_method_name("Insert"), Some(RecordOp::Insert));
    assert_eq!(RecordOp::from_method_name("insert"), Some(RecordOp::Insert));
    assert_eq!(RecordOp::from_method_name("MODIFY"), Some(RecordOp::Modify));
    assert_eq!(RecordOp::from_method_name("delete"), Some(RecordOp::Delete));
    assert_eq!(
        RecordOp::from_method_name("Validate"),
        Some(RecordOp::Validate)
    );
    assert_eq!(RecordOp::from_method_name("Rename"), Some(RecordOp::Rename));
    assert_eq!(
        RecordOp::from_method_name("DeleteAll"),
        Some(RecordOp::DeleteAll)
    );
    assert_eq!(
        RecordOp::from_method_name("modifyall"),
        Some(RecordOp::ModifyAll)
    );
    assert_eq!(RecordOp::from_method_name("Post"), None);
}

/// DeleteAll and ModifyAll raise the Delete and Modify events, and
/// ModifyAll's RunTrigger is its third argument.
#[test]
fn deleteall_and_modifyall_are_record_ops_with_their_run_trigger() {
    let source = r#"codeunit 50100 "Test CU"
{
procedure DoWork()
var
    Cust: Record "Customer";
begin
    Cust.DeleteAll(true);
    Cust.DeleteAll();
    Cust.ModifyAll(Name, 'x', true);
    Cust.ModifyAll(Name, 'x');
end;
}
"#;
    let result = al_syntax::AlParser::parse_quick(source);
    let record_ops: Vec<_> = extract_call_sites(&result.tree, source, "DoWork")
        .into_iter()
        .filter_map(|site| match site {
            CallSite::RecordOp {
                op, run_trigger, ..
            } => Some((op, run_trigger)),
            _ => None,
        })
        .collect();
    assert_eq!(record_ops.len(), 4, "{record_ops:?}");
    for expected in [
        (RecordOp::DeleteAll, true),
        (RecordOp::DeleteAll, false),
        (RecordOp::ModifyAll, true),
        (RecordOp::ModifyAll, false),
    ] {
        assert!(
            record_ops.contains(&expected),
            "{expected:?} in {record_ops:?}"
        );
    }
    assert_eq!(
        record_op_event_names(RecordOp::DeleteAll),
        (
            "OnBeforeDeleteEvent".to_string(),
            "OnAfterDeleteEvent".to_string()
        )
    );
    assert_eq!(
        record_op_event_names(RecordOp::ModifyAll),
        (
            "OnBeforeModifyEvent".to_string(),
            "OnAfterModifyEvent".to_string()
        )
    );
}

#[test]
fn subscriber_arguments_follow_syntax_even_with_nested_comments_and_quotes() {
    let (insight, _) = build_resolved_call_graph(&[
        (
            "/ws/Hubs.al",
            r#"namespace Harvest.Test;
codeunit 50113 "Delivery, Hub" {
    [IntegrationEvent(false, false)]
    local procedure "On Year's End"() begin end;
}"#,
        ),
        (
            "/ws/Handlers.al",
            r#"namespace Harvest.Test;
codeunit 50114 Listeners {
    [eventsubscriber(ObjectType::Codeunit, // historical, name
        Codeunit::Harvest.Test./* name, number */ "Delivery, Hub", 'On Year''s End', '', false, false)]
    local procedure WithComment() begin end;
    [EVENTSUBSCRIBER(ObjectType::Codeunit, 50113, 'On Year''s End', '', false, false)]
    local procedure ById() begin end;
}"#,
        ),
    ]);
    let rows = crate::discovery::subscribers_of(&insight, "");
    assert_eq!(rows.len(), 2, "{rows:?}");
    for row in rows {
        assert_eq!(row.target_object, "Delivery, Hub", "{row:?}");
        assert_eq!(row.target_event, "On Year's End", "{row:?}");
        assert!(row.resolved, "{row:?}");
    }
}

#[test]
fn subscriber_distinguishes_a_numeric_object_name_from_an_id() {
    let (graph, _) = build_resolved_call_graph(&[
        (
            "/ws/Named.al",
            r#"codeunit 50112 "50113" {
    [IntegrationEvent(false, false)]
    local procedure OnNamed() begin end;
}"#,
        ),
        (
            "/ws/Numbered.al",
            r#"codeunit 50113 Dispatcher {
    [IntegrationEvent(false, false)]
    local procedure OnNumbered() begin end;
}"#,
        ),
        (
            "/ws/Handlers.al",
            r#"codeunit 50114 Listeners {
    [EventSubscriber(ObjectType::Codeunit, Codeunit::"50113", 'OnNamed', '', false, false)]
    local procedure ByName() begin end;
    [EventSubscriber(ObjectType::Codeunit, 50113, 'OnNumbered', '', false, false)]
    local procedure ByNumber() begin end;
}"#,
        ),
    ]);
    let rows = crate::discovery::subscribers_of(&graph, "");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].target_object, "50113", "{rows:?}");
    assert_eq!(rows[1].target_object, "Dispatcher", "{rows:?}");
    assert!(rows.iter().all(|row| row.resolved), "{rows:?}");
}

/// Each scored object holds the parse the file index holds, not a copy of
/// its text and tree.
#[test]
fn scored_objects_share_the_indexed_parse() {
    let index = FileIndex::new();
    let two = std::path::PathBuf::from("/proj/Two.al");
    index.add_file(
        two.clone(),
        "table 50100 T\n{\n}\ncodeunit 50101 C\n{\n    procedure P()\n    begin\n        P();\n    end;\n}\n"
            .to_string(),
    );
    let one = std::path::PathBuf::from("/proj/One.al");
    index.add_file(one.clone(), "codeunit 50102 D\n{\n}\n".to_string());
    let scored = scored_objects(&index).unwrap();
    assert_eq!(scored.len(), 3);
    for object in &scored {
        let held = index.cached_parse_entry(&object.path).unwrap();
        assert!(
            std::sync::Arc::ptr_eq(&object.entry, &held),
            "{}",
            object.info.name
        );
    }
}

#[test]
fn tier1_threshold_admits_score_five_in_busy_workspace() {
    // Regression: doc said "score >= 5 OR top 20%" but code only honoured
    // the percentile gate. A workspace where the 80th percentile is 20
    // would drop files with scores 5-19 even though they crossed the 5
    // floor. With the fix, threshold = min(percentile, 5) so the 5 floor
    // is always honoured.
    assert_eq!(tier1_threshold_of(vec![0, 0, 0, 0, 0, 5, 8, 10, 20, 40]), 5);
}

#[test]
fn tier1_threshold_uses_percentile_when_below_five() {
    // Small/quiet workspace where 80th percentile is below 5 — we use
    // the percentile so we don't gate out everything.
    // 80th percentile index is 8 (len * 8 / 10), value is 4. min(4, 5) = 4.
    assert_eq!(tier1_threshold_of(vec![0, 1, 2, 2, 3, 3, 3, 3, 4, 4]), 4);
}

// Indirect and polymorphic dispatch resolution.

/// Build a fully-resolved (node-complete, all-edges) workspace call graph
/// from in-memory AL files, exactly as the daemon's affected-test /
/// coverage paths do.
fn build_resolved_call_graph(files: &[(&str, &str)]) -> (InsightGraph, CallGraph) {
    let file_index = al_source::file_index::FileIndex::new();
    for (name, content) in files {
        file_index.add_file(std::path::PathBuf::from(name), content.to_string());
    }
    let symbols = SymbolIndex::new();
    let mut insight = InsightGraph::new();
    register_workspace_nodes(&file_index, &symbols, &mut insight).unwrap();
    let mut cg = CallGraph::build_from_insight(&insight);
    resolve_all_workspace_call_edges(&file_index, &symbols, &insight, &mut cg).unwrap();
    (insight, cg)
}

fn proc_node(insight: &InsightGraph, kind: ObjectKind, object: &str, method: &str) -> NodeId {
    let key = NodeKey::Procedure(kind, object.to_lowercase(), method.to_lowercase());
    CallGraph::node_id_for(insight, &key)
        .unwrap_or_else(|| panic!("missing procedure node {object}.{method}"))
}

#[test]
fn interface_call_reaches_all_implementors() {
    let iface = r#"interface IFoo
{
procedure Bar()
}
"#;
    let impl_a = r#"codeunit 50101 "Impl A" implements "IFoo"
{
procedure Bar()
begin
end;
}
"#;
    let impl_b = r#"codeunit 50102 "Impl B" implements "IFoo"
{
procedure Bar()
begin
end;
}
"#;
    let caller = r#"codeunit 50100 "Caller CU"
{
procedure Dispatch()
var
    Foo: Interface "IFoo";
begin
    Foo.Bar();
end;
}
"#;
    let unrelated = r#"codeunit 50103 "Unrelated CU"
{
procedure Untouched()
begin
end;
}
"#;
    let (insight, cg) = build_resolved_call_graph(&[
        ("/ws/IFoo.Interface.al", iface),
        ("/ws/ImplA.Codeunit.al", impl_a),
        ("/ws/ImplB.Codeunit.al", impl_b),
        ("/ws/Caller.Codeunit.al", caller),
        ("/ws/Unrelated.Codeunit.al", unrelated),
    ]);

    let dispatch = proc_node(&insight, ObjectKind::Codeunit, "Caller CU", "Dispatch");
    let bar_a = proc_node(&insight, ObjectKind::Codeunit, "Impl A", "Bar");
    let bar_b = proc_node(&insight, ObjectKind::Codeunit, "Impl B", "Bar");
    let untouched = proc_node(&insight, ObjectKind::Codeunit, "Unrelated CU", "Untouched");

    // Reverse reachability (affected-test semantics): both implementors'
    // Bar are reached by the dispatching procedure.
    assert!(
        cg.reachable_callers([bar_a]).contains(&dispatch),
        "interface call must reach Impl A.Bar"
    );
    assert!(
        cg.reachable_callers([bar_b]).contains(&dispatch),
        "interface call must reach Impl B.Bar (ALL implementors)"
    );
    // The unrelated codeunit must NOT be pulled in.
    assert!(
        !cg.reachable_callers([bar_a]).contains(&untouched),
        "unrelated codeunit must not be reachable"
    );

    // Forward (coverage semantics): the dispatch site has indirect edges to
    // both implementors and none to the unrelated procedure.
    let callees: Vec<NodeId> = cg
        .callees_of(dispatch)
        .iter()
        .filter(|e| e.kind == super::super::index::EdgeKind::IndirectCall)
        .map(|e| e.to)
        .collect();
    assert!(callees.contains(&bar_a) && callees.contains(&bar_b));
    assert!(!callees.contains(&untouched));
}

#[test]
fn codeunit_run_reaches_onrun() {
    let worker = r#"codeunit 50201 "Worker CU"
{
trigger OnRun()
begin
end;
}
"#;
    let runner = r#"codeunit 50200 "Runner CU"
{
procedure Kick()
begin
    Codeunit.Run(Codeunit::"Worker CU");
end;
}
"#;
    let unrelated = r#"codeunit 50202 "Other CU"
{
procedure Idle()
begin
end;
}
"#;
    let (insight, cg) = build_resolved_call_graph(&[
        ("/ws/Worker.Codeunit.al", worker),
        ("/ws/Runner.Codeunit.al", runner),
        ("/ws/Other.Codeunit.al", unrelated),
    ]);

    let kick = proc_node(&insight, ObjectKind::Codeunit, "Runner CU", "Kick");
    let onrun = proc_node(&insight, ObjectKind::Codeunit, "Worker CU", "OnRun");
    let idle = proc_node(&insight, ObjectKind::Codeunit, "Other CU", "Idle");

    assert!(
        cg.reachable_callers([onrun]).contains(&kick),
        "Codeunit.Run(Codeunit::\"Worker CU\") must reach Worker CU.OnRun"
    );
    assert!(
        !cg.reachable_callers([onrun]).contains(&idle),
        "an unrelated codeunit must not be reachable from OnRun"
    );
}

#[test]
fn published_event_reaches_subscriber() {
    let publisher = r#"codeunit 50300 "Publisher CU"
{
procedure DoWork()
begin
    OnAfterDoWork();
end;

[IntegrationEvent(false, false)]
local procedure OnAfterDoWork()
begin
end;
}
"#;
    let subscriber = r#"codeunit 50301 "Subscriber CU"
{
[EventSubscriber(ObjectType::Codeunit, Codeunit::"Publisher CU", OnAfterDoWork, '', false, false)]
local procedure HandleAfterDoWork()
begin
end;
}
"#;
    let unrelated = r#"codeunit 50302 "Bystander CU"
{
procedure Watch()
begin
end;
}
"#;
    let (insight, cg) = build_resolved_call_graph(&[
        ("/ws/Publisher.Codeunit.al", publisher),
        ("/ws/Subscriber.Codeunit.al", subscriber),
        ("/ws/Bystander.Codeunit.al", unrelated),
    ]);

    let do_work = proc_node(&insight, ObjectKind::Codeunit, "Publisher CU", "DoWork");
    let handler = CallGraph::node_id_for(
        &insight,
        &NodeKey::Subscriber(
            ObjectKind::Codeunit,
            "subscriber cu".to_string(),
            "handleafterdowork".to_string(),
        ),
    )
    .expect("subscriber node");
    let watch = proc_node(&insight, ObjectKind::Codeunit, "Bystander CU", "Watch");

    // Firing the event from DoWork reaches the subscriber handler.
    assert!(
        cg.reachable_callers([handler]).contains(&do_work),
        "publishing the event must reach its [EventSubscriber] handler"
    );
    // The bystander is untouched.
    assert!(
        !cg.reachable_callers([handler]).contains(&watch),
        "unrelated codeunit must not reach the subscriber"
    );

    // Forward: DoWork has an indirect edge to the subscriber handler.
    let reaches_handler = cg
        .callees_of(do_work)
        .iter()
        .any(|e| e.to == handler && e.kind == super::super::index::EdgeKind::IndirectCall);
    assert!(
        reaches_handler,
        "DoWork → subscriber indirect edge expected"
    );
}

/// In table code `Rec`, `xRec` and a bare record method act on the table
/// itself, and `Rename` raises the rename events, so each reaches the
/// subscribers of the table's events.
#[test]
fn table_code_record_calls_and_rename_reach_table_event_subscribers() {
    let table = r#"table 50310 "Plain"
{
fields { field(1; "No."; Code[20]) { } }
keys { key(PK; "No.") { } }
procedure ByRec()
begin
    Rec.Modify();
end;

procedure ByXRec()
begin
    xRec.Modify();
end;

procedure Bare()
begin
    Modify();
end;

procedure Renames()
begin
    Rename('B');
end;
}
"#;
    let subscriber = r#"codeunit 50311 "Plain Sub"
{
[EventSubscriber(ObjectType::Table, Database::"Plain", 'OnAfterModifyEvent', '', false, false)]
local procedure AfterModify(var Rec: Record "Plain"; var xRec: Record "Plain"; RunTrigger: Boolean)
begin
end;

[EventSubscriber(ObjectType::Table, Database::"Plain", 'OnAfterRenameEvent', '', false, false)]
local procedure AfterRename(var Rec: Record "Plain"; var xRec: Record "Plain"; RunTrigger: Boolean)
begin
end;
}
"#;
    let caller = r#"codeunit 50312 "Plain Caller"
{
procedure RenameIt()
var
    P: Record "Plain";
begin
    P.Rename('B');
end;
}
"#;
    let (insight, cg) = build_resolved_call_graph(&[
        ("/ws/Plain.Table.al", table),
        ("/ws/PlainSub.Codeunit.al", subscriber),
        ("/ws/PlainCaller.Codeunit.al", caller),
    ]);
    let subscriber_node = |name: &str| {
        CallGraph::node_id_for(
            &insight,
            &NodeKey::Subscriber(ObjectKind::Codeunit, "plain sub".into(), name.into()),
        )
        .unwrap_or_else(|| panic!("subscriber node {name}"))
    };
    let after_modify = subscriber_node("aftermodify");
    let after_rename = subscriber_node("afterrename");
    let reaches = |from: NodeId, to: NodeId| cg.callees_of(from).iter().any(|e| e.to == to);
    for method in ["ByRec", "ByXRec", "Bare"] {
        let node = proc_node(&insight, ObjectKind::Table, "Plain", method);
        assert!(reaches(node, after_modify), "{method} reaches AfterModify");
        assert!(!reaches(node, after_rename), "{method} does not rename");
    }
    let renames = proc_node(&insight, ObjectKind::Table, "Plain", "Renames");
    assert!(
        reaches(renames, after_rename),
        "a bare Rename reaches AfterRename"
    );
    let rename_it = proc_node(&insight, ObjectKind::Codeunit, "Plain Caller", "RenameIt");
    assert!(
        reaches(rename_it, after_rename),
        "P.Rename reaches AfterRename"
    );
}

/// An EventSubscriber may name its publisher by a bare object ID, with the
/// kind in the first argument. Both a codeunit event and a table event
/// bound that way are reached from the code that raises them.
#[test]
fn subscribers_bound_by_object_id_are_reached() {
    let publisher = r#"codeunit 50320 "Id Publisher"
{
procedure Raise()
begin
    OnRaise();
end;

[IntegrationEvent(false, false)]
local procedure OnRaise()
begin
end;
}
"#;
    let table = r#"table 50321 "Id Table"
{
fields { field(1; "No."; Code[20]) { } }
keys { key(PK; "No.") { } }
}
"#;
    let subscriber = r#"codeunit 50322 "Id Subscriber"
{
[EventSubscriber(ObjectType::Codeunit, 50320, 'OnRaise', '', false, false)]
local procedure OnRaiseById()
begin
end;

[EventSubscriber(ObjectType::Table, 50321, 'OnAfterInsertEvent', '', false, false)]
local procedure OnInsertById(var Rec: Record "Id Table"; RunTrigger: Boolean)
begin
end;
}
"#;
    let caller = r#"codeunit 50323 "Id Caller"
{
procedure Inserts()
var
    Row: Record "Id Table";
begin
    Row.Insert();
end;
}
"#;
    let (insight, cg) = build_resolved_call_graph(&[
        ("/ws/IdPublisher.Codeunit.al", publisher),
        ("/ws/IdTable.Table.al", table),
        ("/ws/IdSubscriber.Codeunit.al", subscriber),
        ("/ws/IdCaller.Codeunit.al", caller),
    ]);
    let subscriber_node = |name: &str| {
        CallGraph::node_id_for(
            &insight,
            &NodeKey::Subscriber(ObjectKind::Codeunit, "id subscriber".into(), name.into()),
        )
        .unwrap_or_else(|| panic!("subscriber node {name}"))
    };
    let reaches = |from: NodeId, to: NodeId| cg.callees_of(from).iter().any(|e| e.to == to);
    let raise = proc_node(&insight, ObjectKind::Codeunit, "Id Publisher", "Raise");
    assert!(
        reaches(raise, subscriber_node("onraisebyid")),
        "Raise reaches the subscriber bound by codeunit ID"
    );
    let inserts = proc_node(&insight, ObjectKind::Codeunit, "Id Caller", "Inserts");
    assert!(
        reaches(inserts, subscriber_node("oninsertbyid")),
        "Row.Insert reaches the subscriber bound by table ID"
    );
}

/// Every field of a table can declare its own `OnValidate`, and they share
/// one graph node. Only one of them gave the node its edges, so a
/// `Rec.Modify()` in the other field's trigger missed the Modify event
/// subscribers.
#[test]
fn every_same_named_trigger_gives_the_node_its_edges() {
    for (first, second) in [("Rec.Modify();", ""), ("", "Rec.Modify();")] {
        let table = format!(
            r#"table 50330 "Two Validates"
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
}}
"#
        );
        let subscriber = r#"codeunit 50331 "Two Validates Sub"
{
[EventSubscriber(ObjectType::Table, Database::"Two Validates", 'OnAfterModifyEvent', '', false, false)]
local procedure AfterModify(var Rec: Record "Two Validates"; var xRec: Record "Two Validates"; RunTrigger: Boolean)
begin
end;
}
"#;
        let (insight, cg) = build_resolved_call_graph(&[
            ("/ws/TwoValidates.Table.al", &table),
            ("/ws/TwoValidatesSub.Codeunit.al", subscriber),
        ]);
        let on_validate = proc_node(&insight, ObjectKind::Table, "Two Validates", "OnValidate");
        let after_modify = CallGraph::node_id_for(
            &insight,
            &NodeKey::Subscriber(
                ObjectKind::Codeunit,
                "two validates sub".into(),
                "aftermodify".into(),
            ),
        )
        .expect("subscriber node");
        assert!(
            cg.callees_of(on_validate)
                .iter()
                .any(|edge| edge.to == after_modify),
            "OnValidate reaches AfterModify with Name: {first:?} and City: {second:?}"
        );
    }
}

#[test]
fn implements_clause_extracted_from_header() {
    let src = r#"codeunit 50100 "Impl A" implements "IFoo", IBar
{
procedure Bar()
begin
end;
}
"#;
    let result = al_syntax::AlParser::parse_quick(src);
    let ifaces = info_implements_from_tree(result.tree.root_node(), src.as_bytes(), "Impl A");
    assert!(
        ifaces.iter().any(|i| i.eq_ignore_ascii_case("IFoo")),
        "first interface must be captured: {ifaces:?}"
    );
    assert!(
        ifaces.iter().any(|i| i.eq_ignore_ascii_case("IBar")),
        "trailing comma-separated interface must be captured: {ifaces:?}"
    );
}

#[test]
fn codeunit_run_target_parsed() {
    // Literal forms resolve; a variable argument does not.
    assert_eq!(
        parse_codeunit_ref("Codeunit::\"Sales-Post\"").as_deref(),
        Some("Sales-Post")
    );
    assert_eq!(
        parse_codeunit_ref("Codeunit::Worker").as_deref(),
        Some("Worker")
    );
    assert_eq!(parse_codeunit_ref("SomeVariable"), None);
    assert!(is_codeunit_run_method("Run"));
    assert!(is_codeunit_run_method("runmodal"));
    assert!(!is_codeunit_run_method("Post"));
}

/// In a file declaring a table and then a codeunit, the codeunit was not in
/// the graph: registration read only a file's first object and credited it
/// with every procedure in the file.
#[test]
fn every_object_of_a_multi_object_file_gets_its_own_members() {
    let index = FileIndex::new();
    index.add_file(
        PathBuf::from("/workspace/Two.al"),
        r#"table 50150 Ledger
{
    fields
    {
        field(1; "Entry No."; Integer) { }
    }
}

codeunit 50151 Calc
{
    procedure Add()
    begin
        Helper();
    end;

    local procedure Helper()
    begin
    end;
}
"#
        .to_string(),
    );
    let symbols = SymbolIndex::new();
    let mut insight = InsightGraph::new();
    register_workspace_nodes(&index, &symbols, &mut insight).expect("registers");
    let add = NodeKey::Procedure(ObjectKind::Codeunit, "calc".into(), "add".into());
    let helper = NodeKey::Procedure(ObjectKind::Codeunit, "calc".into(), "helper".into());
    assert!(insight.get_node(&add).is_some(), "Calc.Add registered");
    assert!(
        insight
            .get_node(&NodeKey::Procedure(
                ObjectKind::Table,
                "ledger".into(),
                "add".into()
            ))
            .is_none(),
        "Add is not the table's"
    );
    let calc = symbols.get_by_name("Calc");
    assert!(
        calc.iter().any(|entry| entry.methods.len() == 2),
        "{calc:?}"
    );
    let ledger = symbols.get_by_name("Ledger");
    assert!(
        ledger.iter().all(|entry| entry.methods.is_empty()),
        "{ledger:?}"
    );

    let insight = std::sync::Arc::new(insight);
    let mut graph = CallGraph::build_from_insight(&insight);
    resolve_all_workspace_call_edges(&index, &symbols, &insight, &mut graph).expect("resolves");
    let add_id = CallGraph::node_id_for(&insight, &add).unwrap();
    let helper_id = CallGraph::node_id_for(&insight, &helper).unwrap();
    assert!(graph
        .callees_of(add_id)
        .iter()
        .any(|edge| edge.to == helper_id));
}

// Calls that sit in a call argument, behind `this.`, in a section head, or on
// the implicit `Rec` of a page extension.

fn callers_named(cg: &CallGraph, insight: &InsightGraph, callee: NodeId) -> Vec<String> {
    cg.callers_of(callee)
        .iter()
        .filter_map(|edge| {
            match insight
                .graph
                .node_weight(petgraph::graph::NodeIndex::new(edge.from.0))
            {
                Some(InsightNode::Object { name, .. } | InsightNode::Procedure { name, .. }) => {
                    Some(name.clone())
                }
                _ => None,
            }
        })
        .collect()
}

#[test]
fn a_call_in_the_argument_of_another_call_is_an_edge() {
    let (insight, cg) = build_resolved_call_graph(&[(
        "/ws/Args.al",
        r#"codeunit 50100 "Args"
{
    procedure Run()
    begin
        Error(Describe('x'));
    end;

    local procedure Describe(Text: Text): Text
    begin
    end;
}
"#,
    )]);
    let describe = proc_node(&insight, ObjectKind::Codeunit, "Args", "Describe");
    assert_eq!(callers_named(&cg, &insight, describe), vec!["Run"]);
}

#[test]
fn a_call_without_an_argument_list_is_an_edge() {
    let (insight, cg) = build_resolved_call_graph(&[
        (
            "/ws/Tab.al",
            r#"table 50100 Parcel
{
    fields
    {
        field(1; Weight; Integer) { }
        field(2; Cost; Integer) { }
    }
    procedure Refresh() begin end;
    procedure Own() begin Local; end;
    local procedure Local() begin end;
}
"#,
        ),
        (
            "/ws/TabExt.al",
            "tableextension 50101 ParcelExt extends Parcel { procedure Track() begin Refresh; end; }",
        ),
        (
            "/ws/Cu.al",
            r#"codeunit 50100 Caller
{
    trigger OnRun()
    var
        Parcel: Record Parcel;
        Other: Codeunit Other;
        Weight: Integer;
        Any: Interface IAny;
    begin
        Act;
        Weight := GetValue + this.GetValue;
        Parcel.Track;
        Parcel.Weight := Other.Total;
        Weight := Parcel.Cost;
        Any.Go;
        with Parcel do begin
            Refresh;
            Cost := Cost;
        end;
        Loop;
    end;

    procedure Act() begin end;
    procedure GetValue(): Integer begin end;
    procedure Loop() begin Loop; end;
    procedure Alone() begin Alone; end;
    procedure Weight() begin end;
    procedure Cost(): Integer begin end;
}
"#,
        ),
        (
            "/ws/Other.al",
            "codeunit 50101 Other implements IAny { procedure Total(): Integer begin end; procedure Go() begin end; }",
        ),
        ("/ws/IAny.al", "interface IAny { procedure Go(); }"),
        (
            "/ws/Pg.al",
            "page 50100 Card { SourceTable = Parcel; layout { area(Content) { field(F; Shown) { CaptionClass = Title(); } } } trigger OnOpenPage() begin Refresh; end; local procedure Shown(): Text begin end; local procedure Title(): Text begin end; }",
        ),
        (
            "/ws/PgExt.al",
            "pageextension 50101 CardExt extends Card { trigger OnOpenPage() begin Track; end; }",
        ),
    ]);
    for (kind, object, procedure, expected) in [
        (ObjectKind::Codeunit, "Caller", "Act", vec!["OnRun"]),
        (ObjectKind::Codeunit, "Caller", "GetValue", vec!["OnRun"]),
        (
            ObjectKind::Codeunit,
            "Caller",
            "Loop",
            vec!["Loop", "OnRun"],
        ),
        // A local variable has the name, and in the `with` a field has it.
        (ObjectKind::Codeunit, "Caller", "Weight", vec![]),
        (ObjectKind::Codeunit, "Caller", "Cost", vec![]),
        (ObjectKind::Codeunit, "Other", "Total", vec!["OnRun"]),
        (ObjectKind::Codeunit, "Other", "Go", vec!["OnRun"]),
        (ObjectKind::Table, "Parcel", "Local", vec!["Own"]),
        (
            ObjectKind::Table,
            "Parcel",
            "Refresh",
            vec!["OnOpenPage", "OnRun", "Track"],
        ),
        (
            ObjectKind::TableExtension,
            "ParcelExt",
            "Track",
            vec!["OnOpenPage", "OnRun"],
        ),
        (ObjectKind::Page, "Card", "Shown", vec!["Card"]),
        (ObjectKind::Page, "Card", "Title", vec!["Card"]),
    ] {
        let id = proc_node(&insight, kind, object, procedure);
        let mut callers = callers_named(&cg, &insight, id);
        callers.sort();
        callers.dedup();
        assert_eq!(callers, expected, "{object}.{procedure}");
    }
    // A procedure that only calls itself has no other caller.
    let entries: Vec<String> = crate::search::find_entry_points(&insight, Some(&cg))
        .into_iter()
        .filter_map(|node| match node {
            InsightNode::Procedure {
                object_name, name, ..
            } if object_name == "Caller" => Some(name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(entries, ["Alone", "Cost", "OnRun", "Weight"]);
}

#[test]
fn this_dot_call_is_an_edge_to_the_own_object() {
    let (insight, cg) = build_resolved_call_graph(&[(
        "/ws/This.al",
        r#"codeunit 50100 "This CU"
{
    procedure Run()
    begin
        this.Helper();
    end;

    local procedure Helper()
    begin
    end;
}
"#,
    )]);
    let helper = proc_node(&insight, ObjectKind::Codeunit, "This CU", "Helper");
    assert_eq!(callers_named(&cg, &insight, helper), vec!["Run"]);
}

#[test]
fn rec_call_in_a_page_extension_action_reaches_the_table_extension() {
    let (insight, cg) = build_resolved_call_graph(&[
        (
            "/ws/Tab.al",
            r#"table 50100 "Parcel"
{
    fields
    {
        field(1; "No."; Code[20]) { }
    }
}
"#,
        ),
        (
            "/ws/TabExt.al",
            r#"tableextension 50101 "Parcel Ext" extends "Parcel"
{
    procedure Redeliver()
    begin
    end;
}
"#,
        ),
        (
            "/ws/Pg.al",
            r#"page 50102 "Parcel Card"
{
    SourceTable = "Parcel";
    layout
    {
    }
}
"#,
        ),
        (
            "/ws/PgExt.al",
            r#"pageextension 50103 "Parcel Card Ext" extends "Parcel Card"
{
    actions
    {
        addlast(Processing)
        {
            action(Redeliver)
            {
                trigger OnAction()
                begin
                    Rec.Redeliver();
                end;
            }
        }
    }
}
"#,
        ),
    ]);
    let redeliver = proc_node(
        &insight,
        ObjectKind::TableExtension,
        "Parcel Ext",
        "Redeliver",
    );
    assert_eq!(callers_named(&cg, &insight, redeliver), vec!["OnAction"]);
}

#[test]
fn calls_in_a_page_field_and_a_report_column_expression_have_the_object_as_caller() {
    let (insight, cg) = build_resolved_call_graph(&[
        (
            "/ws/Pg.al",
            r#"page 50100 "Cost Page"
{
    SourceTable = Customer;
    layout
    {
        area(Content)
        {
            field(Cost; Format(GetCost()))
            {
                ApplicationArea = All;
            }
        }
    }

    local procedure GetCost(): Decimal
    begin
    end;
}
"#,
        ),
        (
            "/ws/Rep.al",
            r#"reportextension 50101 "Qty Rep" extends "Base Report"
{
    dataset
    {
        add(Line)
        {
            column(Qty; Format(GetQty(Line, 1)))
            {
            }
        }
    }

    local procedure GetQty(Line: Integer; Kind: Integer): Decimal
    begin
    end;
}
"#,
        ),
    ]);
    let cost = proc_node(&insight, ObjectKind::Page, "Cost Page", "GetCost");
    assert_eq!(callers_named(&cg, &insight, cost), vec!["Cost Page"]);
    let qty = proc_node(&insight, ObjectKind::ReportExtension, "Qty Rep", "GetQty");
    assert_eq!(callers_named(&cg, &insight, qty), vec!["Qty Rep"]);
}

#[test]
fn a_call_through_a_global_variable_is_an_edge() {
    let (insight, cg) = build_resolved_call_graph(&[
        (
            "/ws/Lib.al",
            r#"codeunit 50100 "Lib CU"
{
    procedure Calc(): Decimal
    begin
    end;
}
"#,
        ),
        (
            "/ws/Pg.al",
            r#"page 50101 "Glob Page"
{
    layout
    {
        area(Content)
        {
            field(Cost; Lib.Calc())
            {
            }
        }
    }

    trigger OnOpenPage()
    begin
        Lib.Calc();
    end;

    var
        Lib: Codeunit "Lib CU";
}
"#,
        ),
    ]);
    let calc = proc_node(&insight, ObjectKind::Codeunit, "Lib CU", "Calc");
    let mut callers = callers_named(&cg, &insight, calc);
    callers.sort();
    assert_eq!(callers, vec!["Glob Page", "OnOpenPage"]);
}

#[test]
fn an_interface_reaches_the_procedures_of_its_implementers() {
    let file_index = al_source::file_index::FileIndex::new();
    for (name, content) in [
        (
            "/ws/IFoo.Interface.al",
            "interface IFoo\n{\n    procedure Bar();\n}\n",
        ),
        (
            "/ws/Impl.Codeunit.al",
            "codeunit 50101 \"Impl A\" implements IFoo\n{\n    procedure Bar()\n    begin\n    end;\n\n    procedure Other()\n    begin\n    end;\n}\n",
        ),
    ] {
        file_index.add_file(std::path::PathBuf::from(name), content.to_string());
    }
    let symbols = SymbolIndex::new();
    let mut insight = InsightGraph::new();
    register_workspace_nodes(&file_index, &symbols, &mut insight).unwrap();
    let mut cg = CallGraph::build_from_insight(&insight);
    resolve_all_workspace_call_edges(&file_index, &symbols, &insight, &mut cg).unwrap();
    link_interface_implementers(&symbols, &insight, &mut cg);

    let bar = proc_node(&insight, ObjectKind::Codeunit, "Impl A", "Bar");
    let other = proc_node(&insight, ObjectKind::Codeunit, "Impl A", "Other");
    assert!(!cg.callers_of(bar).is_empty(), "Bar is reached from IFoo");
    assert!(
        cg.callers_of(other).is_empty(),
        "Other is not an IFoo member"
    );
}

fn callee_ids(cg: &CallGraph, caller: NodeId) -> Vec<NodeId> {
    cg.callees_of(caller).iter().map(|edge| edge.to).collect()
}

#[test]
fn record_member_call_links_to_table_procedure() {
    let (insight, cg) = build_resolved_call_graph(&[
        (
            "/ws/Thing.Table.al",
            "table 50100 Thing { fields { field(1; Id; Integer) { } } procedure Touch() begin end; }\n",
        ),
        (
            "/ws/Thing.Page.al",
            "page 50100 Thing { procedure Touch() begin end; }\n",
        ),
        (
            "/ws/C.Codeunit.al",
            r#"codeunit 50100 C
{
    procedure Run()
    var
        T: Record Thing;
    begin
        T.Touch();
    end;
}
"#,
        ),
    ]);
    let run = proc_node(&insight, ObjectKind::Codeunit, "C", "Run");
    let touch = proc_node(&insight, ObjectKind::Table, "Thing", "Touch");
    assert_eq!(callee_ids(&cg, run), vec![touch]);
}

#[test]
fn member_call_respects_variable_kind() {
    let (insight, cg) = build_resolved_call_graph(&[
        (
            "/ws/Sales.Codeunit.al",
            "codeunit 50101 Sales { procedure Go() begin end; }\n",
        ),
        (
            "/ws/Sales.Page.al",
            "page 50101 Sales { procedure Go() begin end; }\n",
        ),
        (
            "/ws/D.Codeunit.al",
            r#"codeunit 50102 D
{
    procedure Run()
    var
        S: Codeunit Sales;
    begin
        S.Go();
    end;
}
"#,
        ),
    ]);
    let run = proc_node(&insight, ObjectKind::Codeunit, "D", "Run");
    let go = proc_node(&insight, ObjectKind::Codeunit, "Sales", "Go");
    assert_eq!(callee_ids(&cg, run), vec![go]);
}

#[test]
fn insert_true_links_on_insert_trigger() {
    let (insight, cg) = build_resolved_call_graph(&[
        (
            "/ws/Thing.Table.al",
            r#"table 50100 Thing
{
    fields { field(1; Id; Integer) { } }

    trigger OnInsert()
    begin
    end;
}
"#,
        ),
        (
            "/ws/C.Codeunit.al",
            r#"codeunit 50100 C
{
    procedure WithTrigger()
    var
        T: Record Thing;
    begin
        T.Insert(true);
    end;

    procedure WithoutTrigger()
    var
        T: Record Thing;
    begin
        T.Insert();
    end;
}
"#,
        ),
    ]);
    let on_insert = proc_node(&insight, ObjectKind::Table, "Thing", "OnInsert");
    let with = proc_node(&insight, ObjectKind::Codeunit, "C", "WithTrigger");
    let without = proc_node(&insight, ObjectKind::Codeunit, "C", "WithoutTrigger");
    assert!(callee_ids(&cg, with).contains(&on_insert));
    assert!(!callee_ids(&cg, without).contains(&on_insert));
}

#[test]
fn page_rec_modify_links_source_table() {
    let (insight, cg) = build_resolved_call_graph(&[
        (
            "/ws/Thing.Table.al",
            "table 50100 Thing { fields { field(1; Id; Integer) { } } }\n",
        ),
        (
            "/ws/Thing.Page.al",
            r#"page 50100 "Thing Card"
{
    SourceTable = Thing;

    trigger OnOpenPage()
    begin
        Rec.Modify();
    end;
}
"#,
        ),
        (
            "/ws/Sub.Codeunit.al",
            r#"codeunit 50101 "Thing Sub"
{
    [EventSubscriber(ObjectType::Table, Database::Thing, 'OnAfterModifyEvent', '', false, false)]
    local procedure AfterModify(var Rec: Record Thing; var xRec: Record Thing; RunTrigger: Boolean)
    begin
    end;
}
"#,
        ),
    ]);
    let open = proc_node(&insight, ObjectKind::Page, "Thing Card", "OnOpenPage");
    let after_modify = CallGraph::node_id_for(
        &insight,
        &NodeKey::Subscriber(
            ObjectKind::Codeunit,
            "thing sub".into(),
            "aftermodify".into(),
        ),
    )
    .expect("subscriber node");
    assert!(cg.reachable_callers([after_modify]).contains(&open));
}

/// The head of a section with 10,000 nested parentheses is read on a thread
/// with a 512 KiB stack, and a call inside it is found.
#[test]
fn head_call_sites_of_deeply_nested_parentheses_fit_a_small_stack() {
    let levels = 10_000;
    let source = format!(
        "page 50100 Deep\n{{\n    layout\n    {{\n        area(Content)\n        {{\n            field(Cost; {}Calc(){})\n            {{\n            }}\n        }}\n    }}\n}}\n",
        "(".repeat(levels),
        ")".repeat(levels)
    );
    let sites = std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(move || {
            let result = al_syntax::AlParser::parse_quick(&source);
            let object = result.tree.root_node().named_child(0).unwrap();
            head_call_sites(object, &source)
        })
        .unwrap()
        .join()
        .unwrap();
    assert!(
        sites
            .iter()
            .any(|site| matches!(site, CallSite::BareCall { name } if name == "Calc")),
        "{sites:?}"
    );
}

/// Calls in nested blocks come in source order, before the calls after the
/// block.
#[test]
fn head_call_sites_keep_source_order_across_nested_blocks() {
    let source = "page 50100 Order\n{\n    layout\n    {\n        area(Content)\n        {\n            field(Cost; First(Second(Third())) + Fourth())\n            {\n            }\n        }\n    }\n}\n";
    let result = al_syntax::AlParser::parse_quick(source);
    let object = result.tree.root_node().named_child(0).unwrap();
    let names: Vec<String> = head_call_sites(object, source)
        .into_iter()
        .filter_map(|site| match site {
            CallSite::BareCall { name } => Some(name.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(names, ["First", "Second", "Third", "Fourth"]);
}

/// `Code` is a type keyword and can name a procedure. An index and the list
/// after `in` are flat tokens.
#[test]
fn call_sites_include_keyword_names_indexes_and_lists() {
    let source = "codeunit 50100 Post\n{\n    procedure Start()\n    begin\n        Code();\n        if Kept[Index(Third())] in [One(), Mgt.Two()] then;\n    end;\n}\n";
    let result = al_syntax::AlParser::parse_quick(source);
    let mut names: Vec<String> = extract_call_sites(&result.tree, source, "Start")
        .into_iter()
        .map(|site| match site {
            CallSite::BareCall { name } => name.to_string(),
            CallSite::MemberCall { object, method } => format!("{object}.{method}"),
            other => panic!("{other:?}"),
        })
        .collect();
    names.sort();
    assert_eq!(names, ["Code", "Index", "Mgt.Two", "One", "Third"]);
}

#[test]
fn explicit_page_calls_prefer_visible_source_table_methods() {
    let (insight, cg) = build_resolved_call_graph(&[(
        "/ws/Calls.al",
        r#"
table 50100 "Parcel Box"
{
    fields { field(1; Id; Integer) { } }
    procedure SaveValue() begin end;
    procedure "Save Quoted"() begin end;
    procedure Shadowed() begin end;
    procedure OnSaved() begin end;
    procedure Message() begin end;
    procedure Reset() begin end;
    local procedure PrivateValue() begin end;
}
codeunit 50101 "Parcel Box" { procedure SaveValue() begin end; }
page 50102 Card
{
    SourceTable = "Parcel Box";
    procedure Hidden(SaveValue: Integer) begin SaveValue(); end;
    procedure Caller()
    begin
        SaveValue();
        "save quoted"();
        Shadowed();
        OnSaved();
        Message('test');
        Reset();
        PrivateValue();
    end;
    local procedure Shadowed() begin end;
    [IntegrationEvent(false, false)]
    local procedure OnSaved() begin end;
}
page 50103 Blank { procedure Unbound() begin SaveValue(); end; }
#pragma implicitwith disable
page 50104 Disabled
{
    SourceTable = "Parcel Box";
    procedure DisabledCall() begin SaveValue(); end;
    procedure Qualified() begin Rec.SaveValue(); end;
}
"#,
    )]);
    let caller = proc_node(&insight, ObjectKind::Page, "Card", "Caller");
    let callees = callee_ids(&cg, caller);
    let save = proc_node(&insight, ObjectKind::Table, "Parcel Box", "SaveValue");
    let quoted = proc_node(&insight, ObjectKind::Table, "Parcel Box", "Save Quoted");
    let shadow = proc_node(&insight, ObjectKind::Table, "Parcel Box", "Shadowed");
    let event = proc_node(&insight, ObjectKind::Table, "Parcel Box", "OnSaved");
    assert_eq!(callees.len(), 4, "{callees:?}");
    for expected in [save, quoted, shadow, event] {
        assert!(callees.contains(&expected), "missing {expected:?}");
    }
    let mut callers = callers_named(&cg, &insight, save);
    callers.sort();
    assert_eq!(callers, ["Caller", "Hidden", "Qualified"]);
}

#[test]
fn explicit_page_calls_do_not_guess_between_tables_or_extensions() {
    let (insight, cg) = build_resolved_call_graph(&[
        ("/ws/A.al", "table 50100 Parcel { procedure SaveValue() begin end; }"),
        ("/ws/B.al", "table 50101 Parcel { procedure SaveValue() begin end; }"),
        ("/ws/C.al", "page 50102 Card { SourceTable = Parcel; procedure Caller() begin SaveValue(); end; }"),
        ("/ws/D.al", "table 50103 Box { fields { field(1; Id; Integer) { } } }"),
        ("/ws/E.al", "tableextension 50104 FirstBox extends Box { procedure SaveValue() begin end; procedure UniqueValue() begin end; }"),
        ("/ws/F.al", "tableextension 50105 SecondBox extends Box { procedure SaveValue() begin end; }"),
        ("/ws/G.al", "page 50106 BoxCard { SourceTable = Box; procedure SaveBox() begin SaveValue(); UniqueValue(); end; }"),
    ]);
    let caller = proc_node(&insight, ObjectKind::Page, "Card", "Caller");
    assert!(callee_ids(&cg, caller).is_empty());
    let save_box = proc_node(&insight, ObjectKind::Page, "BoxCard", "SaveBox");
    let unique = proc_node(
        &insight,
        ObjectKind::TableExtension,
        "FirstBox",
        "UniqueValue",
    );
    assert_eq!(callee_ids(&cg, save_box), [unique]);
}

#[test]
fn explicit_page_calls_respect_with_directives_receivers_and_field_expressions() {
    let (insight, cg) = build_resolved_call_graph(&[(
        "/ws/Scope.al",
        r#"
table 50100 Parcel
{
    fields { field(1; Id; Integer) { } }
    procedure Priority(): Date begin end;
    procedure GetValue(): Integer begin end;
    procedure Touch() begin end;
    procedure OnSaved() begin end;
}
table 50101 OtherB { procedure Touch() begin end; procedure GetValue(): Integer begin end; }
page 50105 IndexedCard
{
    SourceTable = Parcel;
    layout { area(Content) { field(Shown; Other[1].GetValue()) { } } }
    var Other: array[2] of Record OtherB;
}
page 50102 Card
{
    SourceTable = Parcel;
    layout { area(Content) { field(Shown; GetValue()) { } } }
    procedure Priority(): Boolean begin end;
    procedure EnabledCall() begin Priority(); end;
    procedure ExplicitPage() begin this.Priority(); end;
    procedure OtherOnly()
    var B: Record OtherB;
    begin
        with B do Touch();
    end;
    procedure Both()
    var B: Record OtherB;
    begin
        with B do Touch();
        Touch();
    end;
}
pageextension 50103 Extra extends Card { procedure ExtensionCall() begin Priority(); end; }
#pragma implicitwith disable
page 50104 Disabled
{
    SourceTable = Parcel;
    layout { area(Content) { field(Shown; GetValue()) { } } }
    procedure Priority(): Boolean begin end;
    procedure DisabledCall() begin Priority(); OnSaved(); end;
    procedure ExplicitRecord() begin Rec.Priority(); end;
    [IntegrationEvent(false, false)]
    local procedure OnSaved() begin end;
}
"#,
    )]);
    let callers = |kind, object: &str, method: &str| {
        let mut names = callers_named(&cg, &insight, proc_node(&insight, kind, object, method));
        names.sort();
        names
    };
    assert_eq!(
        callers(ObjectKind::Table, "Parcel", "Priority"),
        ["EnabledCall", "ExplicitRecord", "ExtensionCall"]
    );
    assert_eq!(
        callers(ObjectKind::Page, "Card", "Priority"),
        ["ExplicitPage"]
    );
    assert_eq!(
        callers(ObjectKind::Page, "Disabled", "Priority"),
        ["DisabledCall"]
    );
    assert_eq!(callers(ObjectKind::Table, "Parcel", "Touch"), ["Both"]);
    assert_eq!(callers(ObjectKind::Table, "Parcel", "GetValue"), ["Card"]);
    assert!(callers(ObjectKind::Table, "Parcel", "OnSaved").is_empty());
    let event = CallGraph::node_id_for(
        &insight,
        &NodeKey::Event(ObjectKind::Page, "disabled".into(), "onsaved".into()),
    )
    .unwrap();
    assert_eq!(callers_named(&cg, &insight, event), ["DisabledCall"]);
}

#[test]
fn explicit_page_calls_keep_conditional_pragmas_in_package_summaries() {
    let source = r#"#pragma implicitwith disable
#if ENABLED
#pragma implicitwith enable
#endif
page 50100 Card { SourceTable = Parcel; procedure RunIt() begin SaveValue(); end; }
"#;
    for (symbols, expected) in [(vec![], vec![]), (vec!["ENABLED".to_owned()], vec![0usize])] {
        let parsed = al_syntax::AlParser::parse_quick_with_symbols(source, &symbols);
        let summary =
            SourceFileSummary::from_tree_with_symbols("Card.al", &parsed.tree, source, &symbols);
        let json = serde_json::to_vec(&summary).unwrap();
        let decoded: SourceFileSummary = serde_json::from_slice(&json).unwrap();
        let calls = &decoded.objects[0].calls.get("runit").unwrap()[0];
        assert_eq!(calls.implicit_calls.as_ref(), expected.as_slice());
    }
}
