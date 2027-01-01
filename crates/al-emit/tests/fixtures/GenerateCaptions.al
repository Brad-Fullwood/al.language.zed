table 50100 "Probe Table"
{
    fields
    {
        field(1; Id; Integer) {}
        field(2; Status; Option) { OptionMembers = " ",Open,"In Progress"; }
        field(3; Fixed; Option) { OptionMembers = A,B; OptionCaption = 'First,Second'; Caption = 'Explicit'; }
    }
}
page 50100 "Probe Page"
{
    PageType = Card;
    layout { area(Content) { group(Details) {} } }
    actions
    {
        area(Processing)
        {
            group(Tasks)
            {
                action(ExecuteTask) { ApplicationArea = All; }
                action(PrivateTask) { Caption = 'Secret', Locked = true; }
                action(NamedTask) { Caption = 'Run now'; }
            }
        }
    }
}
page 50101 "Named Page" { PageType = Card; Caption = 'Custom title'; }
page 50102 "Locked Page" { PageType = Card; Caption = 'Private title', Locked = true; }
codeunit 50100 "Probe Code" {}
enum 50100 "Probe Enum" { value(0; Alpha) {} }
report 50100 "Probe Report" { ProcessingOnly = true; dataset { dataitem(Row; "Probe Table") {} } }
query 50100 "Probe Query" { elements { dataitem(Row; "Probe Table") { column(KeyId; Id) {} } } }
xmlport 50100 "Probe Xml" { schema { textelement(Root) { textelement(Child) {} } } }
