//! The sources compile with the Microsoft compiler (18.0.43.1464), and each
//! expected call is one that it binds to a procedure.

use super::*;

fn descendants<'a>(node: Node<'a>, kind: &str) -> Vec<Node<'a>> {
    let mut cursor = node.walk();
    let mut found = Vec::new();
    for child in node.children(&mut cursor) {
        if child.kind() == kind {
            found.push(child);
        }
        found.extend(descendants(child, kind));
    }
    found
}

/// Each implicit call in the first object of `source` as `Name`,
/// `Receiver.Name` or `Name[records]`. `!` marks a name that the procedures of
/// the object do not have.
fn calls(source: &str) -> Vec<String> {
    let result = crate::AlParser::new().parse(source);
    let root = result.tree.root_node();
    assert!(!root.has_error(), "syntax error in {source}");
    let object = descendants(root, "object_declaration")[0];
    let names = ObjectNames::new(object, source);
    let mut found: Vec<(usize, String)> = Vec::new();
    let mut add = |calls: Vec<ImplicitCall>| {
        for call in calls {
            let text = match call.target {
                CallTarget::Member(receiver) => {
                    let receiver = receiver
                        .and_then(|node| node_text_clean(node, source.as_bytes()))
                        .unwrap_or_else(|| "?".into());
                    format!("{receiver}.{}", call.name)
                }
                CallTarget::Bare { records, own } => {
                    let records: Vec<String> = records
                        .into_iter()
                        .map(|record| match record {
                            RecordScope::With(name) => format!("with {name}"),
                            RecordScope::Table(name) => name,
                            RecordScope::SourceTableOf(page) => format!("source of {page}"),
                            RecordScope::Base(name) => format!("base {name}"),
                        })
                        .collect();
                    let mut text = format!("{}{}", if own { "" } else { "!" }, call.name);
                    if !records.is_empty() {
                        text.push_str(&format!("[{}]", records.join(", ")));
                    }
                    text
                }
            };
            found.push((call.node.start_byte(), text));
        }
    };
    for declaration in names.in_object() {
        add(declaration.calls);
    }
    found.sort();
    found.into_iter().map(|(_, text)| text).collect()
}

/// The calls in a procedure of a codeunit that declares `A`, `B` without
/// parameters, `P(Integer)` with one, and a global `G`.
fn in_codeunit(locals: &str, statements: &str) -> Vec<String> {
    calls(&format!(
        "codeunit 50100 C\n{{\n    var\n        G: Integer;\n\n    procedure Run()\n    {locals}\n    begin\n        {statements}\n    end;\n\n    procedure A(): Integer begin end;\n    procedure B(): Integer begin end;\n    procedure P(X: Integer) begin end;\n}}\n"
    ))
}

#[test]
fn a_name_without_arguments_calls_a_procedure_of_the_object() {
    for (statements, expected) in [
        ("A;", vec!["A"]),
        ("G := A;", vec!["A"]),
        ("G := a + B * 2;", vec!["a", "B"]),
        ("G += A;", vec!["A"]),
        ("G := -A;", vec!["A"]),
        ("if A = 1 then B;", vec!["A", "B"]),
        ("while A > 0 do B;", vec!["A", "B"]),
        ("for G := A to B do P(A);", vec!["A", "B", "A"]),
        ("if G in [A, 2 .. B] then exit;", vec!["A", "B"]),
        ("case G of A: B; end;", vec!["A", "B"]),
        ("P(A);", vec!["A"]),
        ("asserterror A;", vec!["A"]),
        ("G := \"A\";", vec!["A"]),
        // `P` needs an argument, and `A()` is a call that
        // `collect_call_sites` returns.
        ("P(1); A(); G := B();", vec![]),
        ("Message('A'); // A", vec![]),
    ] {
        assert_eq!(in_codeunit("", statements), expected, "{statements}");
    }
}

#[test]
fn a_nearer_variable_hides_the_procedure() {
    assert_eq!(
        in_codeunit("var A: Integer; B: Integer;", "G := A + B; A := 1;"),
        Vec::<String>::new()
    );
    let parameter = "codeunit 50100 C { procedure Run(A: Integer) R: Integer begin R := A; end; procedure A() begin end; procedure R() begin end; }";
    assert_eq!(calls(parameter), Vec::<String>::new());
}

#[test]
fn an_index_is_an_expression() {
    assert_eq!(
        in_codeunit("var L: array[9] of Integer;", "G := L[A] + L[G];"),
        ["A"]
    );
}

#[test]
fn an_enum_value_or_object_name_is_not_a_call() {
    let source = "codeunit 50100 C { procedure Run() var E: Enum Color; begin E := Color::Red; E := E::Blue; Codeunit.Run(Codeunit::Red); end; procedure Red() begin end; procedure Blue() begin end; procedure Color2() begin end; }";
    assert_eq!(calls(source), Vec::<String>::new());
}

#[test]
fn a_member_is_returned_with_its_receiver() {
    assert_eq!(
        in_codeunit(
            "var T: Record T; U: Codeunit U;",
            "T.Refresh; G := this.A; G := U.Get().Count; T.Amount := U.Total; T.Modify();"
        ),
        ["T.Refresh", "this.A", "?.Count", "U.Total"]
    );
}

#[test]
fn a_recursive_procedure_calls_itself() {
    let source = "codeunit 50100 C { procedure Loop() begin Loop; end; }";
    assert_eq!(calls(source), ["Loop"]);
}

#[test]
fn a_field_argument_names_a_field() {
    let locals = "var T: Record T; U: Codeunit U;";
    for (statements, expected) in [
        ("T.SetRange(A, B);", vec!["B"]),
        ("T.CalcFields(A, B);", vec![]),
        ("T.Validate(A);", vec![]),
        ("U.Validate(A);", vec!["A"]),
        ("T.Copy(A);", vec!["A"]),
    ] {
        assert_eq!(in_codeunit(locals, statements), expected, "{statements}");
    }
}

#[test]
fn a_with_record_comes_before_the_locals() {
    assert_eq!(
        in_codeunit(
            "var T: Record T; L: Integer;",
            "with T do begin L := A; Amount := G; end;"
        ),
        ["A[with T]", "!G[with T]"]
    );
}

#[test]
fn the_implicit_record_comes_before_the_object() {
    let page = "page 50100 P { SourceTable = T; layout { area(Content) { field(F; Total) { CaptionClass = Cap(); } field(Total; Rec.Name) { } } } trigger OnOpenPage() var L: Integer; begin L := A; Refresh; end; procedure A(): Integer begin end; local procedure Total(): Integer begin end; local procedure Cap(): Text begin end; }";
    assert_eq!(
        calls(page),
        ["Total[T]", "Cap[T]", "Rec.Name", "A[T]", "!Refresh[T]"]
    );
    let codeunit = "codeunit 50100 C { TableNo = T; trigger OnRun() begin A; end; procedure A() begin end; procedure B() begin A; end; }";
    assert_eq!(calls(codeunit), ["A[T]", "A"]);
    let report = "report 50100 R { dataset { dataitem(Item; T) { column(C; A + 1) { } trigger OnAfterGetRecord() begin A; end; } } procedure A(): Integer begin end; }";
    assert_eq!(calls(report), ["A[T]", "A[T]"]);
}

#[test]
fn an_extension_reaches_the_object_it_extends() {
    let table = "tableextension 50100 X extends T { procedure Run() begin Refresh; A; end; procedure A() begin end; }";
    assert_eq!(calls(table), ["!Refresh[base T]", "A"]);
    let page = "pageextension 50100 X extends P { trigger OnOpenPage() begin Refresh; end; }";
    assert_eq!(calls(page), ["!Refresh[source of P, base P]"]);
}

#[test]
fn section_names_and_literal_properties_are_not_calls() {
    let page = "page 50100 P { PageType = Card; layout { area(Content) { group(A) { Caption = 'A'; field(B; G) { ApplicationArea = A; Visible = V; } } } } var G: Integer; V: Boolean; procedure A() begin end; procedure B() begin end; }";
    assert_eq!(calls(page), Vec::<String>::new());
    let table = "table 50100 T { fields { field(1; A; Code[20]) { CaptionClass = B; } field(2; C; Integer) { CalcFormula = count(T where(A = field(A))); FieldClass = FlowField; } } keys { key(PK; A) { } } procedure A() begin end; procedure B(): Text begin end; }";
    assert_eq!(calls(table), ["B"]);
}

#[test]
fn dataset_source_binding_requires_a_single_field_in_the_second_argument() {
    let src = r#"report 50100 R {
    dataset {
        dataitem(D; Demo."Sales Header") {
            column(Amount; /* description */ Amount) { }
            column(Other; Format(Amount)) { }
            column(Qualified; D.Amount) { }
            column(Calculated; Amount + 1) { }
            column(Literal; 'Amount') { }
        }
    }
}"#;
    let tree = crate::AlParser::new().parse(src).tree;
    assert!(!tree.root_node().has_error());
    let mut targets = Vec::new();
    for name in descendants(tree.root_node(), "identifier") {
        let Some(binding) = dataitem_binding(name, src.as_bytes()) else {
            continue;
        };
        let target = match binding {
            DataItemBinding::Name => None,
            DataItemBinding::Source { table } => Some(table),
        };
        targets.push((name.utf8_text(src.as_bytes()).unwrap(), target));
    }
    assert_eq!(
        targets,
        [
            ("Amount", None),
            ("Amount", Some("Sales Header".into())),
            ("Other", None),
            ("Qualified", None),
            ("Calculated", None),
            ("Literal", None),
        ]
    );
}
