// Synthetic source for static inspection. No live tables or posting.
table 50140 "Demo Dispatch"
{
    TableType = Temporary;
    fields
    {
        field(1; "Entry No."; Integer) { }
        field(2; "Route Code"; Code[10]) { }
    }
    keys { key(PK; "Entry No.") { } }
}

codeunit 50141 "Demo Routing"
{
    procedure Book(var Dispatch: Record "Demo Dispatch")
    begin
        Dispatch."Route Code" := 'ROAD';
        OnBooked(Dispatch);
    end;

    [IntegrationEvent(false, false)]
    local procedure OnBooked(var Dispatch: Record "Demo Dispatch")
    begin
    end;

    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Demo Routing", 'OnBooked', '', false, false)]
    local procedure ApplyOverride(var Dispatch: Record "Demo Dispatch")
    begin
        Dispatch.Validate("Route Code", 'RAIL');
    end;

    // Independent leads. The caller supplies the field number.
    procedure ImportValue(var Dispatch: Record "Demo Dispatch"; FieldNumber: Integer; Value: Variant)
    var
        Target: RecordRef;
        Slot: FieldRef;
    begin
        Target.GetTable(Dispatch);
        Slot := Target.Field(FieldNumber);
        Slot.Value := Value;
    end;

    // Deliberately absent dependency for the unresolved-symbol example.
    procedure Delegate(var Dispatch: Record "Demo Dispatch")
    var
        Partner: Codeunit "Missing Route Provider";
    begin
        Partner.Apply(Dispatch);
    end;
}

page 50142 "Demo Dispatch Card"
{
    PageType = Card;
    SourceTable = "Demo Dispatch";
    layout
    {
        area(Content)
        {
            field(RouteCode; Rec."Route Code") { ApplicationArea = All; }
        }
    }
    actions
    {
        area(Processing)
        {
            action(Book)
            {
                ApplicationArea = All;
                trigger OnAction()
                var
                    Routing: Codeunit "Demo Routing";
                begin
                    Routing.Book(Rec);
                end;
            }
        }
    }
}

report 50143 "Demo Dispatch List"
{
    dataset
    {
        dataitem(Dispatch; "Demo Dispatch")
        {
            column(RouteCode; Dispatch."Route Code") { }
        }
    }
}

table 50144 "Other Dispatch"
{
    fields { field(2; "Route Code"; Code[10]) { } }

    procedure Other(var D: Record "Other Dispatch"; var Original: Record "Demo Dispatch")
    begin
        D."Route Code" := 'OTHER';
        D.Validate("Route Code", 'ROAD');
        // Original."Route Code" := 'ROAD';
        Message('Original."Route Code"');
        Original.Validate("Route Code");
    end;
}
