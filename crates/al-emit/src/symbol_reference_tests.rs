//! Differential regression: the native `SymbolReference.json` emitter must
//! reproduce alc's output for a representative project. The fixtures are real
//! alc 17.0.34 output (`testdata/rich_alc_symbolreference.json`) for the AL in
//! `testdata/rich_sample.al`, so this guards the emitter without needing the
//! toolchain at test time. Regenerate the fixtures if the targeted toolchain
//! changes (see the spike doc).

use serde_json::Value;

use super::symbol_extract::extract_objects;
use super::symbol_reference::{
    build_symbol_reference, build_symbol_reference_with_internals, ExternalSymbols, ObjectRef,
    SymbolRefMeta,
};
use al_symbols::model::ObjectKind;

/// A subtype defined in a referenced app resolves to its `ModuleId` + `Id`, and
/// that id flows into the method-signature hash (verified byte-identical to alc
/// for `Record Customer` against Base App, /tmp/xapp).
#[test]
fn external_subtype_emits_module_id_and_id() {
    let mut external = ExternalSymbols::default();
    external.resolver.insert(
        (ObjectKind::Table, "customer".to_string()),
        ObjectRef {
            id: 18,
            name: String::new(),
            namespace: String::new(),
            module_id: Some("437dbf0e-84ff-417a-965d-ed2bb9650972".to_string()),
        },
    );
    let src = "codeunit 50100 \"CU\" { procedure DoIt(var Cust: Record Customer): Boolean \
               begin exit(true); end; }";
    let objects = extract_objects(src, "src/Lib.al");
    let doc = build_symbol_reference(&objects, &min_app_meta(), &external);
    let method = &doc["Codeunits"][0]["Methods"][0];
    let subtype = &method["Parameters"][0]["TypeDefinition"]["Subtype"];
    assert_eq!(subtype["ModuleId"], "437dbf0e-84ff-417a-965d-ed2bb9650972");
    assert_eq!(subtype["Name"], "Customer");
    assert_eq!(subtype["Id"], 18);
    // The resolved id (18) folds into the disambiguating method-signature hash.
    assert_eq!(method["Id"], 168268624);
}

fn min_app_meta() -> SymbolRefMeta {
    SymbolRefMeta {
        runtime_version: "14.0".to_string(),
        app_id: "aaaaaaaa-1111-2222-3333-444444444444".to_string(),
        name: "Min App".to_string(),
        publisher: "Spike".to_string(),
        version: "1.0.0.0".to_string(),
    }
}

#[test]
fn namespaces_are_emitted_as_nested_segments_and_round_trip_with_identity() {
    let source = r#"namespace Contoso.Sales;

codeunit 50100 "Namespaced API"
{
    procedure Run()
    begin
    end;
}
"#;
    let objects = extract_objects(source, "src/Api.al");
    assert_eq!(objects[0].entry.namespace, "Contoso.Sales");

    let document = build_symbol_reference(&objects, &min_app_meta(), &Default::default());
    assert_eq!(document["Namespaces"][0]["Name"], "Contoso");
    assert_eq!(document["Namespaces"][0]["Namespaces"][0]["Name"], "Sales");
    assert_eq!(
        document["Namespaces"][0]["Namespaces"][0]["Codeunits"][0]["Name"],
        "Namespaced API"
    );

    let bytes = serde_json::to_vec(&document).unwrap();
    let entries = al_symbols::read_symbol_reference_bytes(&bytes, "Min App").unwrap();
    let entry = entries
        .iter()
        .find(|entry| entry.name == "Namespaced API")
        .unwrap();
    assert_eq!(entry.namespace, "Contoso.Sales");
}

#[test]
fn permission_grants_round_trip_in_public_symbol_surface() {
    let source = r#"codeunit 50100 "Target API"
{
}

permissionset 50101 "API User"
{
    Assignable = true;
    Permissions = codeunit "Target API" = X;
}
"#;
    let objects = extract_objects(source, "src/Permissions.al");
    let document = build_symbol_reference(&objects, &min_app_meta(), &Default::default());
    let bytes = serde_json::to_vec(&document).unwrap();
    let entries = al_symbols::read_symbol_reference_bytes(&bytes, "Min App").unwrap();
    let permission_set = entries
        .iter()
        .find(|entry| entry.name == "API User")
        .unwrap();
    assert_eq!(
        permission_set.permissions,
        vec![al_symbols::PermissionSymbol {
            permission_object: 5,
            object_id: 50100,
            value: 16,
        }]
    );
}

const SHARED_NAME_PERMISSIONS: &str = r#"table 50200 "Setup"
{
    fields { field(1; "Code"; Code[10]) { } }
}

page 50201 "Setup"
{
    PageType = Card;
    SourceTable = "Setup";
}

permissionset 50202 "Setup User"
{
    Assignable = true;
    Permissions = tabledata "Setup" = RIMD,
                  table "Setup" = X,
                  page "Setup" = X;
}
"#;

/// A table and a page sharing a name each resolve to their own id in a
/// permission set, and the page's SourceTable still resolves to the table.
#[test]
fn permission_targets_resolve_by_object_kind_and_name() {
    let objects = extract_objects(SHARED_NAME_PERMISSIONS, "src/Setup.al");
    let document = build_symbol_reference(&objects, &min_app_meta(), &Default::default());
    let bytes = serde_json::to_vec(&document).unwrap();
    let entries = al_symbols::read_symbol_reference_bytes(&bytes, "Min App").unwrap();
    let set = entries.iter().find(|e| e.name == "Setup User").unwrap();
    let targets: Vec<(i32, i32)> = set
        .permissions
        .iter()
        .map(|p| (p.permission_object, p.object_id))
        .collect();
    assert_eq!(targets, vec![(0, 50200), (1, 50200), (8, 50201)]);
    assert_eq!(
        document["Pages"][0]["Properties"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["Name"] == "SourceTable")
            .unwrap()["Value"],
        "50200"
    );
}

/// A referenced-app table and page sharing a name resolve per kind, and a
/// project page shadows only the referenced page of that name.
#[test]
fn external_resolver_is_kind_aware_and_project_shadows_same_kind_only() {
    let mut external = ExternalSymbols::default();
    for (kind, id) in [(ObjectKind::Table, 18), (ObjectKind::Page, 21)] {
        external.resolver.insert(
            (kind, "customer".to_string()),
            ObjectRef {
                id,
                name: String::new(),
                namespace: String::new(),
                module_id: Some("437dbf0e-84ff-417a-965d-ed2bb9650972".to_string()),
            },
        );
    }
    let src = r#"page 50300 "Customer" { PageType = Card; }
permissionset 50301 "PS"
{
    Assignable = true;
    Permissions = tabledata "Customer" = R, page "Customer" = X;
}
"#;
    let objects = extract_objects(src, "src/Customer.al");
    let document = build_symbol_reference(&objects, &min_app_meta(), &external);
    let bytes = serde_json::to_vec(&document).unwrap();
    let entries = al_symbols::read_symbol_reference_bytes(&bytes, "Min App").unwrap();
    let set = entries.iter().find(|e| e.name == "PS").unwrap();
    let targets: Vec<(i32, i32)> = set
        .permissions
        .iter()
        .map(|p| (p.permission_object, p.object_id))
        .collect();
    assert_eq!(targets, vec![(0, 18), (8, 50300)]);
}

/// Lowercase letters are indirect grants: the direct bit shifted left by 5,
/// as Microsoft's packages encode them (`Rimd` is 449 in Base Application).
#[test]
fn indirect_permission_letters_are_encoded_above_the_direct_ones() {
    let source = r#"table 50100 Ledger
{
    fields { field(1; "Entry No."; Integer) { } }
}

permissionset 50101 Poster
{
    Permissions = tabledata Ledger = Rimd,
        tabledata Ledger = RIMD,
        tabledata Ledger = rm;
}
"#;
    let objects = extract_objects(source, "src/Permissions.al");
    let document = build_symbol_reference(&objects, &min_app_meta(), &Default::default());
    let values: Vec<i64> = document["PermissionSets"][0]["Permissions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|grant| grant["Value"].as_i64().unwrap())
        .collect();
    assert_eq!(values, vec![449, 15, 160]);
}

/// The inline control add-in `PublicKeyToken` is the first 8 bytes of
/// `SHA256(app name)` in lowercase hex — derived from the app name, not the
/// add-in name. Known-answer vector verified against alc.
#[test]
fn control_addin_public_key_token_is_sha256_of_app_name() {
    let objects = extract_objects(
        "controladdin \"Spike Addin\" { RequestedHeight = 100; }",
        "src/Lib.al",
    );
    let doc = build_symbol_reference(&objects, &min_app_meta(), &Default::default());
    let addins = doc
        .get("ControlAddIns")
        .and_then(|v| v.as_array())
        .expect("ControlAddIns");
    let token = addins[0]
        .get("PublicKeyToken")
        .and_then(|v| v.as_str())
        .unwrap();
    // SHA256("Min App")[..8] — independent of the add-in's own name.
    assert_eq!(token, "223c864cfb3cf5d7");
    let meta_name = addins[0]
        .get("MetadataName")
        .and_then(|v| v.as_str())
        .unwrap();
    assert_eq!(meta_name, "Spike_Addin");
}

const SAMPLE_AL: &str = include_str!("testdata/rich_sample.al");
// The interface id (2128762046) was recomputed with the decompiled alc 18.0 algorithm
// (`CalculateInterfaceId`, masked to 31 bits). The original capture held -223137433 from an
// older alc. emit_differential confirms the same shape against alc 18.0 and 18.1.
const ALC_GOLDEN: &str = include_str!("testdata/rich_alc_symbolreference.json");

/// Drop empty arrays so "absent" and "[]" compare equal (alc always emits a
/// core set of empty group arrays; the native emitter omits them — semantically
/// identical).
fn normalize(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .filter_map(|(k, val)| {
                    let nv = normalize(val);
                    if matches!(&nv, Value::Array(a) if a.is_empty()) {
                        None
                    } else {
                        Some((k.clone(), nv))
                    }
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(normalize).collect()),
        other => other.clone(),
    }
}

/// A field added to a *base* page (in a referenced app) resolves its type through
/// the referenced base table: page→SourceTable name→(table,field)→type. Verified
/// byte-identical to alc for `Rec."Balance (LCY)"` on Customer Card (/tmp/xapp).
#[test]
fn external_base_table_field_type_resolves_in_page_extension() {
    let mut external = ExternalSymbols::default();
    external.resolver.insert(
        (ObjectKind::Page, "customer card".to_string()),
        ObjectRef {
            id: 21,
            name: String::new(),
            namespace: String::new(),
            module_id: Some("437dbf0e-84ff-417a-965d-ed2bb9650972".to_string()),
        },
    );
    external
        .page_source_tables
        .insert("customer card".to_string(), "Customer".to_string());
    external.field_types.insert(
        ("customer".to_string(), "balance (lcy)".to_string()),
        "Decimal".to_string(),
    );
    let src = "pageextension 50100 \"Ext\" extends \"Customer Card\" { layout { \
               addlast(General) { field(MyAmt; Rec.\"Balance (LCY)\") { ApplicationArea = All; } } } }";
    let objects = extract_objects(src, "src/Lib.al");
    let doc = build_symbol_reference(&objects, &min_app_meta(), &external);
    let field = &doc["PageExtensions"][0]["ControlChanges"][0]["Controls"][0];
    assert_eq!(
        field["TypeDefinition"],
        serde_json::json!({ "Name": "Decimal" })
    );
}

#[test]
fn page_modify_properties_and_customization_defaults_match_alc() {
    let src = r#"
        table 50100 T { fields { field(1; Name; Text[100]) { } } }
        page 50100 P { SourceTable = T; layout { area(content) { field(Name; Rec.Name) { } } } }
        pageextension 50101 PE extends P {
            layout { modify(Name) { Caption = 'Changed'; ToolTip = 'Changed tip'; } }
        }
        pagecustomization PC customizes P {
            layout {
                modify(Name) { Visible = true; }
                addlast(content) { field(CustomizedName; Rec.Name) { Caption = 'Custom'; } }
            }
        }
    "#;
    let objects = extract_objects(src, "src/Pages.al");
    let doc = build_symbol_reference(&objects, &min_app_meta(), &Default::default());

    assert_eq!(
        doc["PageExtensions"][0]["ControlChanges"][0],
        serde_json::json!({
            "Anchor": "Name",
            "ChangeKind": 9,
            "Properties": [
                { "Name": "Caption", "Value": "Changed" },
                { "Name": "ToolTip", "Value": "Changed tip" }
            ]
        })
    );
    assert_eq!(
        doc["PageCustomizations"][0]["ControlChanges"][0],
        serde_json::json!({
            "Anchor": "Name",
            "ChangeKind": 9,
            "Properties": [{ "Name": "Visible", "Value": "true" }]
        })
    );
    let customized =
        &doc["PageCustomizations"][0]["ControlChanges"][1]["Controls"][0]["Properties"];
    assert!(
        customized
            .as_array()
            .unwrap()
            .iter()
            .any(|property| property
                == &serde_json::json!({
                    "Name": "Editable",
                    "Value": "False"
                })),
        "page-customization-added fields must publish Editable=False"
    );
}

#[test]
fn external_report_dataitem_uses_module_qualified_related_table() {
    let mut external = ExternalSymbols::default();
    external.resolver.insert(
        (ObjectKind::Table, "customer".to_string()),
        ObjectRef {
            id: 18,
            name: String::new(),
            namespace: String::new(),
            module_id: Some("437dbf0e-84ff-417a-965d-ed2bb9650972".to_string()),
        },
    );
    let src = r#"report 50100 R {
        dataset { dataitem(Customer; Customer) { column(No; "No.") { } } }
    }"#;
    let objects = extract_objects(src, "src/Report.al");
    let doc = build_symbol_reference(&objects, &min_app_meta(), &external);
    assert_eq!(
        doc["Reports"][0]["DataItems"][0]["RelatedTable"],
        "#437dbf0e84ff417a965ded2bb9650972#Customer"
    );
}

/// `IncludedPermissionSets` keeps each referenced name quoted only when it needs
/// quoting (alc emits `"PS A",PSC`), unlike resolved object-reference properties.
#[test]
fn included_permission_sets_keep_quoting() {
    let src = "permissionset 50100 \"PS A\" { Assignable = true; \
               IncludedPermissionSets = \"PS A\", PSC; }";
    let objects = extract_objects(src, "src/Lib.al");
    let doc = build_symbol_reference(&objects, &min_app_meta(), &Default::default());
    let props = doc["PermissionSets"][0]["Properties"].as_array().unwrap();
    let inc = props
        .iter()
        .find(|p| p["Name"] == "IncludedPermissionSets")
        .expect("IncludedPermissionSets");
    assert_eq!(inc["Value"], "\"PS A\",PSC");
}

/// A `system`-type permission resolves to the platform system-object id from the
/// generated `system_objects.json` table (not in `.alpackages`). Verified
/// byte-identical to alc (Id 5210 for `Tools, Object Designer`, /tmp/hunt).
#[test]
fn system_permission_resolves_platform_object_id() {
    let src = "permissionset 50100 \"PS\" { Assignable = true; \
               Permissions = system \"Tools, Object Designer\" = X; }";
    let objects = extract_objects(src, "src/Lib.al");
    let doc = build_symbol_reference(&objects, &min_app_meta(), &Default::default());
    assert_eq!(
        doc["PermissionSets"][0]["Permissions"][0],
        serde_json::json!({ "PermissionObject": 10, "Value": 16, "Id": 5210 })
    );
}

/// A report's `rendering { layout(...) { ... } }` becomes a `Layouts` entry with
/// the layout's declared properties; a report always carries a `RequestPage`.
#[test]
fn report_rendering_layout_serializes() {
    let src = "table 50100 \"R\" { fields { field(1; \"No.\"; Code[20]) { } } }\n\
               report 50100 \"Rep\" { dataset { dataitem(I; \"R\") { column(N; \"No.\") { } } } \
               rendering { layout(L1) { Type = RDLC; LayoutFile = 'src/l.rdl'; } } }";
    let objects = extract_objects(src, "src/Lib.al");
    let doc = build_symbol_reference(&objects, &min_app_meta(), &Default::default());
    let report = &doc["Reports"][0];
    assert_eq!(
        report["Layouts"],
        serde_json::json!([{
            "Properties": [
                { "Name": "Type", "Value": "RDLC" },
                { "Name": "LayoutFile", "Value": "src/l.rdl" }
            ],
            "Name": "L1"
        }])
    );
    // Even with no `requestpage`, alc emits the default request page.
    assert_eq!(
        report["RequestPage"],
        serde_json::json!({ "Id": 0, "Name": "RequestOptionsPage" })
    );
}

#[test]
fn native_symbol_reference_matches_alc() {
    // The fixture was built from app id aaaaaaaa-…-444444444444 / "Min App".
    let objects = extract_objects(SAMPLE_AL, "src/Lib.al");
    let meta = SymbolRefMeta {
        runtime_version: "14.0".to_string(),
        app_id: "aaaaaaaa-1111-2222-3333-444444444444".to_string(),
        name: "Min App".to_string(),
        publisher: "Spike".to_string(),
        version: "1.0.0.0".to_string(),
    };
    let mine = build_symbol_reference(&objects, &meta, &Default::default());

    let alc: Value = serde_json::from_str(ALC_GOLDEN).expect("golden json");
    assert_eq!(
        normalize(&mine),
        normalize(&alc),
        "native SymbolReference.json diverged from alc output"
    );

    // Stronger guarantee: the serialized bytes are byte-identical to alc's
    // (exact key order, no spaces, every group emitted as alc emits it). The
    // golden was captured verbatim from alc, compact and BOM-stripped.
    let mine_bytes = serde_json::to_string(&mine).expect("serialize");
    assert_eq!(
        mine_bytes,
        ALC_GOLDEN.trim_end_matches('\n'),
        "native SymbolReference.json is not byte-identical to alc output"
    );
}

/// alc records every global variable of an object under `Variables`, with the
/// same `TypeDefinition` shape a field uses, including a resolved `Subtype`.
/// The native emitter wrote them only for reports and report extensions, so a
/// consumer reading global state out of a symbol package (the indexer,
/// go-to-definition into a dependency) saw nothing for a codeunit, a table or
/// a page.
#[test]
fn object_globals_are_emitted_as_variables() {
    let mut external = ExternalSymbols::default();
    external.resolver.insert(
        (ObjectKind::Table, "widget".to_string()),
        ObjectRef {
            id: 50200,
            name: String::new(),
            namespace: String::new(),
            module_id: None,
        },
    );
    let source = r#"codeunit 50100 Hello
{
    var
        Counter: Integer;
        Cust: Record Widget;

    procedure Run()
    begin
    end;
}
"#;
    let objects = extract_objects(source, "src/Hello.al");
    let document = build_symbol_reference(&objects, &min_app_meta(), &external);
    let variables = document["Codeunits"][0]["Variables"]
        .as_array()
        .unwrap_or_else(|| panic!("no Variables array: {}", document["Codeunits"][0]));
    let names: Vec<&str> = variables
        .iter()
        .filter_map(|variable| variable["Name"].as_str())
        .collect();
    assert_eq!(names, vec!["Counter", "Cust"], "{variables:?}");
    assert_eq!(variables[0]["TypeDefinition"]["Name"], "Integer");
    assert_eq!(variables[1]["TypeDefinition"]["Name"], "Record");
    assert_eq!(variables[1]["TypeDefinition"]["Subtype"]["Name"], "Widget");
    assert_eq!(variables[1]["TypeDefinition"]["Subtype"]["Id"], 50200);
}

/// An object that declares no globals gets no `Variables` key, which is what
/// alc writes and what the report path already did.
#[test]
fn an_object_without_globals_has_no_variables_key() {
    let objects = extract_objects("codeunit 50100 Empty { }", "src/Empty.al");
    let document = build_symbol_reference(&objects, &min_app_meta(), &Default::default());
    assert!(
        document["Codeunits"][0].get("Variables").is_none(),
        "{}",
        document["Codeunits"][0]
    );
}

/// A quoted procedure name is stored unquoted, as alc writes it, so the method
/// `Name` in SymbolReference.json is `Post Order`, not `"Post Order"`.
#[test]
fn quoted_procedure_name_is_unquoted() {
    let objects = extract_objects(
        "codeunit 50100 Orders { procedure \"Post Order\"() begin exit(true); end; }",
        "src/Orders.al",
    );
    let document = build_symbol_reference(&objects, &min_app_meta(), &Default::default());
    assert_eq!(document["Codeunits"][0]["Methods"][0]["Name"], "Post Order");
}

#[test]
fn profile_extension_of_dependency_profile_is_module_qualified() {
    // alc 18.1 writes TargetObject as `#<module id, no dashes>#<name>` for a
    // profile extension of a profile in a referenced app, in both the main
    // SymbolReference.json and the per-profile symbol file.
    let mut external = ExternalSymbols::default();
    external.resolver.insert(
        (ObjectKind::Profile, "business manager".to_string()),
        ObjectRef {
            id: 0,
            name: String::new(),
            namespace: String::new(),
            module_id: Some("437dbf0e-84ff-417a-965d-ed2bb9650972".to_string()),
        },
    );
    let src = "profileextension 50100 \"My Profile Ext\" extends \"BUSINESS MANAGER\" { }";
    let objects = extract_objects(src, "src/ProfileExt.al");
    let expected = "#437dbf0e84ff417a965ded2bb9650972#BUSINESS MANAGER";

    let main = build_symbol_reference(&objects, &min_app_meta(), &external);
    assert_eq!(main["ProfileExtensions"][0]["TargetObject"], expected);

    let per_profile = super::symbol_reference::build_profile_symbol_references(&main);
    let (_, bytes) = &per_profile[0];
    let doc: Value = serde_json::from_slice(&bytes[3..]).unwrap();
    assert_eq!(doc["ProfileExtensions"][0]["TargetObject"], expected);
}

/// The text from `<tag>` through `</tag>`, inclusive.
fn element<'a>(xml: &'a str, tag: &str) -> &'a str {
    let start = xml.find(&format!("<{tag}>")).expect("open tag");
    let end = xml.find(&format!("</{tag}>")).expect("close tag") + tag.len() + 3;
    &xml[start..end]
}

#[test]
fn internals_visible_to_matches_alc() {
    use super::manifest::AppManifest;

    // Fixtures are alc 18.1 output for the app.json next to them.
    let app: Value = serde_json::from_str(include_str!(
        "../tests/fixtures/internals_visible_to/app.json"
    ))
    .unwrap();
    let manifest =
        AppManifest::from_app_json(&app, "18.1.43.24897", "2026-11-27T10:17:47.5001240Z");

    let alc_navx = include_str!("../tests/fixtures/internals_visible_to/NavxManifest.xml");
    assert_eq!(
        element(&manifest.to_navx_xml(), "InternalsVisibleTo"),
        element(alc_navx, "InternalsVisibleTo"),
    );

    let alc_json = include_str!("../tests/fixtures/internals_visible_to/SymbolReference.json")
        .trim_start_matches('\u{feff}');
    let alc: Value = serde_json::from_str(alc_json).unwrap();
    let meta = SymbolRefMeta {
        runtime_version: "16.0".to_string(),
        app_id: manifest.app.id.clone(),
        name: manifest.app.name.clone(),
        publisher: manifest.app.publisher.clone(),
        version: manifest.app.version.clone(),
    };
    let ours = build_symbol_reference_with_internals(
        &[],
        &meta,
        &ExternalSymbols::default(),
        &manifest.app.internals_visible_to,
    );
    assert_eq!(
        ours["InternalsVisibleToModules"],
        alc["InternalsVisibleToModules"]
    );
}

/// alc accepts a project codeunit with the same name as a dependency codeunit
/// in another namespace. A reference by full name resolves to the object in
/// that namespace, and an unqualified name resolves to the file's own
/// namespace first (checks-A5.md, codex-06 cross app).
#[test]
fn qualified_reference_resolves_the_dependency_object_of_the_same_name() {
    let mut external = ExternalSymbols::default();
    let library = ObjectRef {
        id: 50150,
        name: String::new(),
        namespace: String::new(),
        module_id: Some("0c1a0001-0000-4000-8000-000000000018".to_string()),
    };
    external.resolver.insert(
        (ObjectKind::Codeunit, "finder".to_string()),
        library.clone(),
    );
    external.resolver.insert(
        (ObjectKind::Codeunit, "sales.tools.finder".to_string()),
        library,
    );
    let src = "namespace Purchases.Tools;\nusing Sales.Tools;\ncodeunit 50100 Finder { \
               procedure Both(Own: Codeunit Purchases.Tools.Finder; \
               Other: Codeunit Sales.Tools.Finder; Plain: Codeunit Finder) begin end; }";
    let objects = extract_objects(src, "src/F.Codeunit.al");
    let doc = build_symbol_reference(&objects, &min_app_meta(), &external);
    let codeunit = &doc["Namespaces"][0]["Namespaces"][0]["Codeunits"][0];
    let parameters = &codeunit["Methods"][0]["Parameters"];
    let subtype = |index: usize| parameters[index]["TypeDefinition"]["Subtype"].clone();
    assert_eq!(subtype(0)["Id"], 50100, "{parameters:#}");
    assert!(subtype(0).get("ModuleId").is_none(), "{parameters:#}");
    assert_eq!(subtype(1)["Id"], 50150, "{parameters:#}");
    assert_eq!(
        subtype(1)["ModuleId"],
        "0c1a0001-0000-4000-8000-000000000018"
    );
    assert_eq!(subtype(2)["Id"], 50100, "{parameters:#}");
}

#[test]
fn page_extension_moves_copy_base_controls_in_source_order() {
    // ControlChanges from alc 18.1.43.24897. The group keeps its original subtree,
    // even though the preceding move targets that group.
    let objects = extract_objects(include_str!("testdata/page_moves.al"), "Moves.al");
    let doc = build_symbol_reference(&objects, &min_app_meta(), &Default::default());
    let groups = &doc["Pages"][0]["Controls"][0]["Controls"];
    let fields = &groups[0]["Controls"];
    assert_eq!(fields[0]["Id"], 353819756);
    assert_eq!(fields[0]["TypeDefinition"]["Name"], "Decimal");
    assert_eq!(fields[0]["Properties"][1]["Value"], "Amount");
    assert_eq!(groups[1]["Controls"][0]["Id"], 1386944361);
    let changes = &doc["PageExtensions"][0]["ControlChanges"];
    assert_eq!(
        changes[0],
        serde_json::json!({
            "Anchor": "OtherGroup", "ChangeKind": 5, "Controls": [fields[1], fields[0]]
        })
    );
    assert_eq!(
        changes[1],
        serde_json::json!({
            "Anchor": "Details", "ChangeKind": 8, "Controls": [groups[1]]
        })
    );
    assert_eq!(changes[2]["Anchor"], "ThirdValue");
    assert_eq!(changes[3]["Anchor"], "Content");
    assert_eq!(changes[3]["Controls"][0]["Id"], 255177226);
}

#[test]
fn page_extension_moves_leave_unknown_external_controls_unresolved() {
    let mut external = ExternalSymbols::default();
    external.resolver.insert(
        (ObjectKind::Page, "remote".into()),
        ObjectRef {
            id: 42,
            name: "Remote".into(),
            namespace: String::new(),
            module_id: Some("437dbf0e-84ff-417a-965d-ed2bb9650972".into()),
        },
    );
    let objects = extract_objects(
        r#"page 50100 Unrelated { layout { area(Content) { group(Details) {} } } }
           pageextension 50101 PE extends Remote { layout { movefirst(content; details) } }"#,
        "Remote.al",
    );
    let doc = build_symbol_reference(&objects, &min_app_meta(), &external);
    assert_eq!(
        doc["PageExtensions"][0]["ControlChanges"],
        serde_json::json!([
            { "Anchor": "content", "ChangeKind": 5 }
        ])
    );
}

#[test]
fn page_extension_action_moves_preserve_the_base_tree_and_other_changes() {
    // Pages and PageExtensions from alc 18.1.43.24897, runtime 17.0.
    // Removing the four moves produced the same SymbolReference.json.
    let source = include_str!("testdata/page_action_moves.al");
    let expected: Value =
        serde_json::from_str(include_str!("testdata/page_action_moves.json")).unwrap();
    let meta = SymbolRefMeta {
        runtime_version: "17.0".into(),
        ..min_app_meta()
    };
    let mut objects = extract_objects(source, "Moves.al");
    let doc = build_symbol_reference(&objects, &meta, &Default::default());
    assert_eq!(doc["Pages"], expected["Pages"]);
    assert_eq!(doc["PageExtensions"], expected["PageExtensions"]);

    let changes = &mut objects[1].action_changes;
    let moves: Vec<_> = changes.drain(..4).collect();
    assert_eq!(moves[0].moved_names, ["secondvalue", "first, value"]);
    assert_eq!(
        doc,
        build_symbol_reference(&objects, &meta, &Default::default())
    );

    objects[1].action_changes = moves;
    let only_moves = build_symbol_reference(&objects, &meta, &Default::default());
    assert_eq!(only_moves["Pages"], expected["Pages"]);
    assert!(only_moves["PageExtensions"][0]
        .get("ActionChanges")
        .is_none());
}

#[test]
fn page_extension_action_moves_keep_unknown_external_anchors_as_written() {
    let mut external = ExternalSymbols::default();
    external.resolver.insert(
        (ObjectKind::Page, "remote".into()),
        ObjectRef {
            id: 50100,
            name: "Remote".into(),
            namespace: String::new(),
            module_id: Some("437dbf0e-84ff-417a-965d-ed2bb9650972".into()),
        },
    );
    // The unrelated local page has the same numeric ID as the external one.
    let objects = extract_objects(
        r#"page 50100 Unrelated { actions { area(Processing) { action(DoIt) {} } } }
           pageextension 50101 PE extends Remote {
               actions {
                   movefirst(processing; doit)
                   modify(doit) { Visible = false; }
               }
           }"#,
        "Remote.al",
    );
    let doc = build_symbol_reference(&objects, &min_app_meta(), &external);
    assert_eq!(
        doc["PageExtensions"][0]["ActionChanges"],
        serde_json::json!([{
            "Anchor": "doit", "ChangeKind": 9,
            "Properties": [{"Name": "Visible", "Value": "false"}]
        }])
    );
}

const ENUM_EXTENSION: &str = r#"enumextension 50150 MoreKinds extends "Ordered Kind"
{
    value(50150; Both) { Implementation = IAlpha = AlphaImpl, IZed = ZedImpl; }
    value(50151; Partial) { Implementation = IAlpha = AlphaImpl; }
}"#;

// alc 18.1.43.24897, two apps. The extension lists assignments in reverse
// order, then omits the first slot despite the base having a default for it.
#[test]
fn enum_extension_uses_dependency_slots_only_for_an_unambiguous_target() {
    let entries = al_symbols::app_reader::read_symbol_reference_bytes(
        br#"{"EnumTypes":[{"Id":50100,"Name":"Ordered Kind","ImplementedInterfaces":["IZed","IAlpha"]}],
             "Codeunits":[{"Id":50101,"Name":"ZedImpl"},{"Id":50102,"Name":"AlphaImpl"}]}"#,
        "EnumBase",
    )
    .unwrap();
    let objects = extract_objects(ENUM_EXTENSION, "Ext.al");
    let values = |external: &ExternalSymbols| {
        let doc = build_symbol_reference(&objects, &min_app_meta(), external);
        let values = &doc["EnumExtensionTypes"][0]["Values"];
        [0, 1].map(|i| {
            values[i]["Properties"][0]["Value"]
                .as_str()
                .unwrap()
                .to_owned()
        })
    };
    let mut external = ExternalSymbols::default();
    let module = "85000000-1000-4000-8000-000000000001";
    for entry in &entries {
        external.resolver.insert(
            (entry.kind, entry.name.to_lowercase()),
            ObjectRef {
                id: entry.id,
                name: entry.name.clone(),
                module_id: Some(module.into()),
                ..Default::default()
            },
        );
    }
    let base = entries.iter().find(|e| e.kind == ObjectKind::Enum).unwrap();
    assert_eq!(values(&external), ["50102,50101", "50102"]);
    external.enum_interfaces.record(module, base);
    assert_eq!(values(&external), ["50101,50102", "0,50102"]);
    external
        .enum_interfaces
        .record("85000000-1000-4000-8000-000000000002", base);
    assert_eq!(values(&external), ["50102,50101", "50102"]);
}

#[test]
fn enum_default_and_unknown_implementations_keep_distinct_slots() {
    let objects = extract_objects(
        r#"codeunit 50101 ZedImpl implements IZed { }
        codeunit 50102 AlphaImpl implements IAlpha { }
        enum 50100 "Ordered Kind" implements IZed, IAlpha
        {
            DefaultImplementation = IAlpha = AlphaImpl, IZed = ZedImpl;
            UnknownValueImplementation = IAlpha = AlphaImpl;
            value(0; Original) { }
        }"#,
        "Base.al",
    );
    let doc = build_symbol_reference(&objects, &min_app_meta(), &ExternalSymbols::default());
    let properties = &doc["EnumTypes"][0]["Properties"];
    assert_eq!(properties[0]["Name"], "DefaultImplementation");
    assert_eq!(properties[0]["Value"], "50101,50102");
    assert_eq!(properties[1]["Name"], "UnknownValueImplementation");
    assert_eq!(properties[1]["Value"], "0,50102");
}

#[test]
fn enum_extension_reads_interface_order_from_packaged_base() {
    let base = tempfile::tempdir().unwrap();
    let extension = tempfile::tempdir().unwrap();
    std::fs::write(
        base.path().join("app.json"),
        r#"{"id":"85000000-1000-4000-8000-000000000001","name":"EnumBase",
            "publisher":"Probe","version":"1.0.0.0","platform":"29.0.0.0",
            "runtime":"18.0","idRanges":[{"from":50100,"to":50149}]}"#,
    )
    .unwrap();
    std::fs::write(
        base.path().join("Base.al"),
        r#"interface IZed { }
        interface IAlpha { }
        codeunit 50101 ZedImpl implements IZed { }
        codeunit 50102 AlphaImpl implements IAlpha { }
        enum 50100 "Ordered Kind" implements IZed, IAlpha
        {
            Extensible = true;
            DefaultImplementation = IAlpha = AlphaImpl, IZed = ZedImpl;
            UnknownValueImplementation = IAlpha = AlphaImpl;
            value(0; Original) { }
        }"#,
    )
    .unwrap();
    let build = |dir: &std::path::Path| {
        crate::build_app_from_project(dir, "18.1.43.24897", "2027-01-01T00:00:00Z").unwrap()
    };
    let dependency = build(base.path());
    let packages = extension.path().join(".alpackages");
    std::fs::create_dir(&packages).unwrap();
    std::fs::write(packages.join(dependency.file_name), dependency.bytes).unwrap();
    std::fs::write(
        extension.path().join("app.json"),
        r#"{"id":"85000000-1000-4000-8000-000000000002","name":"EnumExt",
            "publisher":"Probe","version":"1.0.0.0","platform":"29.0.0.0",
            "runtime":"18.0","idRanges":[{"from":50150,"to":50199}],
            "dependencies":[{"id":"85000000-1000-4000-8000-000000000001",
                "name":"EnumBase","publisher":"Probe","version":"1.0.0.0"}]}"#,
    )
    .unwrap();
    std::fs::write(extension.path().join("Ext.al"), ENUM_EXTENSION).unwrap();
    let built = build(extension.path());
    let bytes =
        al_symbols::app_inspect::read_app_entry(&built.bytes, "SymbolReference.json").unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    let doc: Value = serde_json::from_str(al_types::regular_file::strip_utf8_bom(text)).unwrap();
    let values = &doc["EnumExtensionTypes"][0]["Values"];
    assert_eq!(values[0]["Properties"][0]["Value"], "50101,50102");
    assert_eq!(values[1]["Properties"][0]["Value"], "0,50102");
}
