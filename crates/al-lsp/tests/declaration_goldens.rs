//! The outline and shipped highlight query see exactly the same tree.
//! Each highlight records a zero-based byte position and the text it spans.
//! Indented outline entries give the corresponding UTF-16 selection ranges.
use al_syntax::{extract_document_symbols, walk_tree, AlParser, SyntaxDocumentSymbol};
use std::fmt::Write;
use std::time::{Duration, Instant};
use tree_sitter::{Query, QueryCursor, StreamingIterator, Tree};

const ROUTER: &str = include_str!("declaration_goldens/ParcelRouter.al");
const STATUS: &str = include_str!("declaration_goldens/ParcelStatus.al");
const TRACKING: &str = include_str!("declaration_goldens/ParcelTracking.al");
const SERVICE: &str = include_str!("declaration_goldens/ParcelService.al");

fn query() -> Query {
    Query::new(
        &al_syntax::parser::language(),
        include_str!("../../../languages/al/highlights.scm"),
    )
    .unwrap()
}

fn snapshot(query: &Query, tree: &Tree, source: &str) -> String {
    // As in the grammar's corpus_queries test, the last visible capture
    // covering a leaf wins. An identifier can be both @variable and @type.
    let mut cursor = QueryCursor::new();
    let mut stream = cursor.captures(query, tree.root_node(), source.as_bytes());
    let mut captures = Vec::new();
    while let Some((m, i)) = stream.next() {
        let capture = m.captures[*i];
        let name = query.capture_names()[capture.index as usize];
        if !name.starts_with('_') {
            captures.push((capture.node.byte_range(), name));
        }
    }
    let mut text = String::new();
    walk_tree(tree.root_node(), &mut |node| {
        if !matches!(
            node.kind(),
            "identifier" | "quoted_identifier" | "directive" | "inactive_code"
        ) {
            return;
        }
        let pos = node.start_position();
        let name = captures
            .iter()
            .rev()
            .find(|(span, _)| span.start <= node.start_byte() && span.end >= node.end_byte())
            .map_or("missing", |(_, name)| *name);
        writeln!(
            text,
            "{}:{} @{name} {}",
            pos.row,
            pos.column,
            source[node.byte_range()].trim_end()
        )
        .unwrap();
    });
    outline(&extract_document_symbols(tree, source), 0, &mut text);
    text
}

fn outline(symbols: &[SyntaxDocumentSymbol], depth: usize, out: &mut String) {
    for symbol in symbols {
        let r = symbol.selection_range;
        writeln!(
            out,
            "{}{}:{}-{}:{} {:?} {}",
            "  ".repeat(depth),
            r.start.line,
            r.start.character,
            r.end.line,
            r.end.character,
            symbol.kind,
            symbol.name
        )
        .unwrap();
        if let Some(children) = &symbol.children {
            outline(children, depth + 1, out);
        }
    }
}

fn check(query: &Query, source: &str, defines: &[&str], expected: &str) {
    let result = AlParser::parse_quick_with_symbols(source, defines);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert!(!result.tree.root_node().has_error());
    let actual = snapshot(query, &result.tree, source);
    assert_eq!(actual, expected, "defines {defines:?}\n{actual}");
}

const ROUTER_GOLDEN: &str = r#"0:10 @type Orchard
0:18 @type Dispatch
2:15 @type "Parcel Router"
4:14 @function RouteParcel
4:26 @variable.parameter ParcelNo
6:8 @function.call CheckParcel
6:20 @variable ParcelNo
9:20 @function CheckParcel
9:32 @variable.parameter ParcelNo
11:11 @variable ParcelNo
12:12 @function.builtin.al Error
0:0-0:27 Namespace Orchard.Dispatch
2:15-2:30 Class Parcel Router
  4:14-4:25 Function RouteParcel
    5:4-5:9 Struct begin
  9:20-9:31 Function CheckParcel
    10:4-10:9 Struct begin
      11:8-11:10 Operator if ParcelNo = ''
"#;

#[test]
fn declarations_and_extension_targets() {
    let query = query();
    check(&query, ROUTER, &[], ROUTER_GOLDEN);
    check(
        &query,
        STATUS,
        &[],
        r#"0:10 @type Orchard
0:18 @type Dispatch
2:11 @type "Parcel Status"
4:4 @property Extensible
4:17 @constant.builtin true
6:13 @variable Pending
7:13 @variable "Prêt à livrer"
0:0-0:27 Namespace Orchard.Dispatch
2:11-2:26 Enum Parcel Status
  6:13-6:20 EnumMember Pending
  7:13-7:28 EnumMember Prêt à livrer
"#,
    );
    check(
        &query,
        TRACKING,
        &[],
        r#"0:10 @type Orchard
0:18 @type Dispatch
2:21 @type "Parcel Tracking"
2:47 @type "Parcel Header"
6:21 @variable "Tracking No."
8:12 @property Caption
10:21 @variable "Delivery Status"
10:45 @type.builtin "Parcel Status"
12:12 @property Caption
0:0-0:27 Namespace Orchard.Dispatch
2:21-2:38 Class Parcel Tracking
  4:4-4:10 Struct fields
    6:21-6:35 Field Tracking No.
    10:21-10:38 Field Delivery Status
"#,
    );
}

#[test]
fn only_the_active_interface_method_is_a_symbol() {
    let query = query();
    check(
        &query,
        SERVICE,
        &[],
        r#"0:10 @type Orchard
0:18 @type Dispatch
2:10 @type "Parcel Service"
4:0 @keyword.directive #if EXPRESS
5:4 @comment.unused procedure RouteExpress(ParcelNo: Code[20]);
6:0 @keyword.directive #else
7:14 @function "Route Parcel"
7:29 @variable.parameter ParcelNo
8:0 @keyword.directive #endif
0:0-0:27 Namespace Orchard.Dispatch
2:10-2:26 Interface Parcel Service
  7:14-7:28 Function Route Parcel
"#,
    );
    check(
        &query,
        SERVICE,
        &["EXPRESS"],
        r#"0:10 @type Orchard
0:18 @type Dispatch
2:10 @type "Parcel Service"
4:0 @keyword.directive #if EXPRESS
5:14 @function RouteExpress
5:27 @variable.parameter ParcelNo
6:0 @keyword.directive #else
7:4 @comment.unused procedure "Route Parcel"(ParcelNo: Code[20]);
8:0 @keyword.directive #endif
0:0-0:27 Namespace Orchard.Dispatch
2:10-2:26 Interface Parcel Service
  5:14-5:26 Function RouteExpress
"#,
    );
}

#[test]
fn incomplete_call_keeps_the_earlier_procedure() {
    let query = query();
    let before = AlParser::parse_quick(ROUTER).tree;
    let edited = ROUTER.replace("number.');", "number.';");
    let after = AlParser::parse_editor_tree::<&str>(&edited, &[], Some((ROUTER, before)));
    assert!(after.root_node().has_error());
    let fresh = AlParser::parse_quick(&edited);
    let actual = snapshot(&query, &after, &edited);
    assert_eq!(actual, snapshot(&query, &fresh.tree, &edited));
    assert_eq!(actual, ROUTER_GOLDEN);
}

/// Run with --nocapture for local timings. Only correctness gates this test.
#[test]
fn large_table_edits_match_a_fresh_outline() {
    let mut source = String::from("table 50123 \"Parcel Ledger\"\n{\n    fields\n    {\n");
    for i in 1..=1000 {
        writeln!(source, "        field({i}; \"Route {i}\"; Code[20])\n        {{\n            Caption = 'Route {i}';\n        }}").unwrap();
    }
    source.push_str("    }\n}\n");
    let mut tree = AlParser::parse_editor_tree::<&str>(&source, &[], None);
    let mut incremental = Duration::ZERO;
    let mut full = Duration::ZERO;
    let mut name = "Route 500";
    for next in ["Route 500A", "Route 500AB", "Route 500B", "Route 500"] {
        let edited = source.replacen(name, next, 1);
        let start = Instant::now();
        tree = AlParser::parse_editor_tree::<&str>(&edited, &[], Some((&source, tree)));
        let symbols = extract_document_symbols(&tree, &edited);
        incremental += start.elapsed();

        let start = Instant::now();
        let fresh = AlParser::parse_editor_tree::<&str>(&edited, &[], None);
        let expected = extract_document_symbols(&fresh, &edited);
        full += start.elapsed();
        assert!(!tree.root_node().has_error() && !fresh.root_node().has_error());
        let fields = symbols[0].children.as_ref().unwrap()[0]
            .children
            .as_ref()
            .unwrap();
        assert_eq!(fields.len(), 1000);
        assert_eq!(fields[499].name, next);
        let mut actual_text = String::new();
        let mut expected_text = String::new();
        outline(&symbols, 0, &mut actual_text);
        outline(&expected, 0, &mut expected_text);
        assert_eq!(actual_text, expected_text);
        name = next;
        source = edited;
    }
    println!("{} bytes, 1000 fields, four parse + outline passes: full {full:?}, incremental {incremental:?}", source.len());
}
