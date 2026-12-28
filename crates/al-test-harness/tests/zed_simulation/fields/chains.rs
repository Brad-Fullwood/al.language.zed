//! Zed asks for completions after the dot even though the member is
//! missing. Follow that request through a prefix and an accepted call.
use super::{hints::open, FILE};
use al_test_harness::{completion_labels, definition_start_line, hover_content, LspClient};

const CHAIN: &str = r#"namespace Dispatch.Tasks;
codeunit 50110 "Print Text"
{
    procedure TryPrint()
    var
        Received: Boolean;
        Headings: array[5] of Text;
        Labels: List of [Text];
        Map: Dictionary of [Integer, Codeunit "Chain Print Unit"];
        Entry: Text;
        Payload: JsonObject;
        Header: HttpHeaders;
        Package: ModuleInfo;
        Issue: ErrorInfo;
    begin
        Received := Format('📦.)(::').StartsWith('Check');
        Received := CopyStr('Hello', 1, 3).StartsWith('Check');
        Received := 'D''Art. 😀).body'.Substring(2).StartsWith('Check');
        Received := ("Text.(A)"() + ' copy').StartsWith('Check');
        Received := Headings[1].StartsWith('Check');
        Received := Labels.Get(1).StartsWith('Check');
        Received := Entry.Split(',').Get(1).StartsWith('Check');
        Received := Entry.Split(Labels).GetRange(1, 1).Get(1).StartsWith('Check');
        Received := Entry.Split(',', ';', '::').Get(1).StartsWith('Check');
        Received := Payload.Keys().Get(1).StartsWith('Check');
        Received := Payload.Values().Get(1).AsValue().AsText().StartsWith('Check');
        Received := Header.Keys().Get(1).StartsWith('Check');
        Received := Package.Dependencies().Get(1).Name().StartsWith('Check');
        Received := Issue.CustomDimensions().Get(Entry).StartsWith('Check');
        Received := Map.Get(1).Title().StartsWith('Check');
        Received := GetPrinter().Title().StartsWith('Check');
        Received := GetPrinter('TEXT').StartsWith('Check');
        Received := GetPrinter().CanPrint('Check');
        Received := GetPrinter(false).CanPrint('Check');
        Received := GetPrinter
            ."Title(Report)"() /* ready */ .StartsWith('Check');
        Received := "Text.(A)"() // keep the receiver
            .StartsWith('Check');
    end;

    local procedure "Text.(A)"(): Text
    begin
        exit('Desk');
    end;

    local procedure GetPrinter(): Codeunit "Chain Print Unit"
    var
        Device: Codeunit "Chain Print Unit";
    begin
        exit(Device);
    end;

    local procedure GetPrinter(Enabled: Boolean): Codeunit "Chain Print Unit"
    begin
        exit(GetPrinter());
    end;

    local procedure GetPrinter(Title: Text): Text
    begin
        exit(Title);
    end;
}

codeunit 50111 "Chain Print Unit"
{
    procedure Title(): Text
    begin
        exit('Unit');
    end;
    procedure "Title(Report)"(): Text
    begin
        exit('Unit');
    end;
    procedure CanPrint(Contents: Text): Boolean
    begin
        exit(Contents <> '');
    end;
}
"#;

async fn type_call(client: &mut LspClient, row: u32, line: &str) {
    let (before, tail) = line.rsplit_once('.').unwrap();
    let tail = tail.strip_suffix(';').unwrap();
    let (name, _) = tail.split_once('(').unwrap();
    let (label, other) = match name {
        "StartsWith" => ("Value:", "CanPrint"),
        "CanPrint" => ("Contents:", "StartsWith"),
        _ => panic!("unexpected method {name}"),
    };
    let start = before.encode_utf16().count() as u32 + 1;
    let end = start + tail.encode_utf16().count() as u32;
    let dot = (row, start);
    client.change_range_no_wait(FILE, dot..(row, end), "").await;
    let items = client.triggered_completion(FILE, row, start, '.').await;
    let partial = (row, start + 2);
    client
        .change_range_no_wait(FILE, dot..dot, &tail[..2])
        .await;
    let typed = client.completion(FILE, row, partial.1).await;
    for reply in [items, typed] {
        let names = completion_labels(&reply);
        assert!(
            names.contains(&name) && !names.contains(&other) && !names.contains(&"Message"),
            "{line} {names:?}"
        );
    }

    client
        .change_range_no_wait(FILE, partial..partial, &tail[2..])
        .await;
    let argument = start + name.len() as u32 + 1;
    let signature = client.signature_help(FILE, row, argument).await.unwrap();
    let first = &signature["signatures"][0]["parameters"][0]["label"];
    assert!(
        first.as_str().is_some_and(|text| text.starts_with(label)),
        "{line} {signature}"
    );
    let hints = client.inlay_hints(FILE, row, row + 1).await;
    let labels: Vec<_> = hints
        .iter()
        .filter(|h| h["position"]["character"] == argument)
        .filter_map(|h| h["label"].as_str())
        .collect();
    assert_eq!(labels, [label], "{line} {hints:?}");
    let hover = client.hover(FILE, row, start + 1).await.unwrap();
    let help = hover_content(&hover).unwrap();
    assert!(help.contains(name) && help.contains(label), "{line} {help}");
    if name == "CanPrint" {
        let definition = client.definition(FILE, row, start + 1).await.unwrap();
        let target = definition_start_line(&definition).unwrap();
        assert!(CHAIN
            .lines()
            .nth(target as usize)
            .unwrap()
            .contains("procedure CanPrint"));
    }
}

#[tokio::test]
async fn dot_prefix_and_accepted_call_follow_the_receivers_return_type() {
    let (_project, mut client) = open(CHAIN, &[]).await;
    let mut calls = 0;
    for (row, line) in CHAIN.lines().enumerate() {
        if line.ends_with("('Check');") {
            type_call(&mut client, row as u32, line).await;
            calls += 1;
        }
    }
    client.shutdown().await;
    assert_eq!(calls, 21);
}

#[tokio::test]
async fn incomplete_or_non_text_receivers_do_not_keep_the_previous_text_menu() {
    let (_project, mut client) = open(CHAIN, &[]).await;
    let (row, line) = CHAIN
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("GetPrinter('TEXT')."))
        .unwrap();
    let row = row as u32;
    let start = line.find("GetPrinter").unwrap() as u32;
    let mut previous = "GetPrinter('TEXT')";
    for (expr, expected) in [
        ("GetPrinter('ready')", Some("StartsWith")),
        ("GetPrinter(Unfinished)", None),
        ("GetPrinter(true)", Some("CanPrint")),
        ("Payload.Keys().Get(1)", Some("StartsWith")),
        ("Payload.Values().Get(1)", None),
        ("Entry.Split(',').Get(1)", Some("StartsWith")),
        ("Entry.Split(',').Get(1, Entry)", None),
        ("Labels.Get(1, Headings[1])", None),
        ("GetPrinter('text')", Some("StartsWith")),
        ("'x'", None),
        ("'📦'", Some("StartsWith")),
    ] {
        let end = start + previous.encode_utf16().count() as u32;
        client
            .change_range_no_wait(FILE, (row, start)..(row, end), expr)
            .await;
        let after_dot = start + expr.encode_utf16().count() as u32 + 1;
        let items = client.completion(FILE, row, after_dot).await;
        let methods = completion_labels(&items);
        for name in ["StartsWith", "CanPrint", "Message"] {
            assert_eq!(
                methods.contains(&name),
                expected == Some(name),
                "{expr} {methods:?}"
            );
        }
        previous = expr;
    }
    client.shutdown().await;
}
