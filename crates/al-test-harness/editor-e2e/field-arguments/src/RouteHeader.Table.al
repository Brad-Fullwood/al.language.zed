table 50112 "Route Header"
{
    fields
    {
        field(1; "Entry No."; Integer) { }
        field(2; Status; Option)
        {
            OptionMembers = Draft,"On Hold","begin";
        }
        field(3; "Previous Status"; Option)
        {
            OptionMembers = Draft,"On Hold","begin";
        }
    }
    keys
    {
        key(PK; "Entry No.") { Clustered = true; }
    }

    procedure CheckRoute()
    var
        Rows: array[2] of Record "Route Header";
        Status: Option Standard,Express;
    begin
        SetRange("Previous Status", "Previous Status"::Draft);
        Rec.Validate(Status, Rec.Status::Draft);
        Status := Status::Standard;
        Rec.Status := Rec.Status::Draft;
        SendBy(0);
        Rows[1].Status := 0;
        Rec."Previous Status" := ReadRoute().Status::Draft;
    end;

    local procedure ReadRoute(): Record "Route Header"
    begin
        exit(Rec);
    end;

    local procedure SendBy(ShipMode: Option Post,,"Next Day")
    begin
        if ShipMode = ShipMode::"Next Day" then
            Message('Expedite');
    end;
}
