table 50191 "Chk Find Row"
{
    DataClassification = SystemMetadata;

    fields
    {
        field(1; Id; Integer) { }
        field(2; Amount; Decimal) { }
        field(3; Dt; Date) { }
        field(4; Txt; Text[30]) { }
        field(5; Cd; Code[20]) { }
    }

    keys
    {
        key(PK; Id) { Clustered = true; }
        key(AmountKey; Amount) { }
        key(DtKey; Dt) { }
        key(TxtKey; Txt) { }
        key(CdKey; Cd) { }
    }
}

table 50176 "Chk Rec Item"
{
    Caption = 'Rec Item Cap';
    DataClassification = SystemMetadata;

    fields
    {
        field(1; "No."; Code[20]) { Caption = 'No. Cap'; }
        field(2; Description; Text[50]) { Caption = 'Desc Cap'; }
        field(3; Qty; Integer) { }
        field(4; Amount; Decimal) { Caption = 'Amount Cap'; }
        field(5; "Posting Date"; Date) { Caption = 'Posting Date Cap'; }
        field(6; Status; Option)
        {
            Caption = 'Status Cap';
            OptionMembers = Open,"In Progress",Closed;
            OptionCaption = 'Open Cap,In Progress Cap,Closed Cap';
        }
        field(7; Plain; Option) { OptionMembers = Alpha,"Beta Two"; }
        field(8; Color; Enum "Chk Color") { Caption = 'Color Cap'; }
        field(9; "Group Code"; Code[20]) { Caption = 'Group Code Cap'; TableRelation = "Chk Rec Group"; }
        field(10; Flag; Boolean) { Caption = 'Flag Cap'; }
    }

    keys
    {
        key(PK; "No.") { Clustered = true; }
    }
}

table 50177 "Chk Rec Group"
{
    Caption = 'Rec Group Cap';
    DataClassification = SystemMetadata;

    fields
    {
        field(1; Code; Code[20]) { Caption = 'Group Cap'; }
        field(2; Name; Text[30]) { }
    }

    keys
    {
        key(PK; Code) { Clustered = true; }
    }

    trigger OnInsert()
    begin
        if Name = 'ASK' then
            if Confirm('Insert group?') then;
    end;
}

table 50178 "Chk Rec NoCap"
{
    DataClassification = SystemMetadata;

    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Name; Text[30]) { }
        field(3; Qty; Integer) { }
    }

    keys
    {
        key(PK; "No.") { Clustered = true; }
    }
}

table 50179 "Chk Rec Line"
{
    Caption = 'Rec Line Cap';
    DataClassification = SystemMetadata;

    fields
    {
        field(1; "Doc No."; Code[20]) { Caption = 'Doc No. Cap'; }
        field(2; "Line No."; Integer) { Caption = 'Line No. Cap'; }
        field(3; Qty; Decimal) { }
    }

    keys
    {
        key(PK; "Doc No.", "Line No.") { Clustered = true; }
    }
}

enum 50171 "Chk NoZero"
{
    Extensible = false;
    value(1; One) { Caption = 'One Cap'; }
    value(2; Two) { Caption = 'Two Cap'; }
}

enum 50172 "Chk NoCap"
{
    Extensible = false;
    value(0; First) { }
    value(1; "Second One") { }
}

interface "Chk Iface"
{
    procedure Work(var X: Integer);
}

codeunit 50176 "Chk Fill"
{
    procedure Fill()
    var
        R: Record "Chk Find Row";
    begin
        R.Reset();
        R.DeleteAll();
        Add(1, 50, 20260105D, 'Blue Chair', 'A');
        Add(2, 100, 20260106D, 'A&B', 'AB');
        Add(3, 150, 20260107D, 'b', 'B');
        Add(4, 200, 0D, '', 'B1');
        Add(5, 250, 20260110D, 'N', 'C');
        Add(6, 300, 20260111D, 'a*b', 'AA');
        Add(7, 350, 20260112D, 'x|y', 'BA');
        Add(8, 400, 20260113D, 'a..b', 'A1');
        Add(9, 450, 20260114D, '@a', 'AB1');
        Add(10, 500, 20260115D, 'abc', 'BB');
        Add(11, 550, 20260116D, 'Abc', 'b2');
        Add(12, 600, 20260117D, 'B', 'D');
    end;

    local procedure Add(Id: Integer; Amount: Decimal; Dt: Date; Txt: Text[30]; Cd: Code[20])
    var
        R: Record "Chk Find Row";
    begin
        R.Init();
        R.Id := Id;
        R.Amount := Amount;
        R.Dt := Dt;
        R.Txt := Txt;
        R.Cd := Cd;
        R.Insert();
    end;

    procedure Ids(var R: Record "Chk Find Row"): Text
    var
        Res: Text;
    begin
        if R.FindSet() then
            repeat
                if Res <> '' then
                    Res += ',';
                Res += Format(R.Id);
            until R.Next() = 0;
        exit('[' + Res + ']');
    end;

    procedure Clean()
    var
        RI: Record "Chk Rec Item";
        RG: Record "Chk Rec Group";
        RN: Record "Chk Rec NoCap";
        RL: Record "Chk Rec Line";
        FR: Record "Chk Find Row";
    begin
        RI.DeleteAll();
        RG.DeleteAll();
        RN.DeleteAll();
        RL.DeleteAll();
        FR.DeleteAll();
    end;

    procedure Flush()
    var
        RI: Record "Chk Rec Item";
        RN: Record "Chk Rec NoCap";
        RL: Record "Chk Rec Line";
        FR: Record "Chk Find Row";
    begin
        if RI.FindFirst() then;
        if RN.FindFirst() then;
        if RL.FindFirst() then;
        if FR.FindFirst() then;
    end;

    procedure AddItem(No: Code[20])
    var
        RI: Record "Chk Rec Item";
    begin
        RI.Init();
        RI."No." := No;
        RI.Insert();
    end;
}

codeunit 50177 "Chk Try Helper"
{
    var
        Log: Text;

    procedure ExitEarly(X: Integer): Integer
    begin
        if X < 0 then
            exit(0);
        exit(X * 2);
    end;

    [TryFunction]
    procedure TryVar(var X: Integer)
    var
        R: Record "Chk Find Row";
    begin
        X := 5;
        R.Init();
        R.Id := 900;
        R.Insert();
        Error('E var');
    end;

    [TryFunction]
    procedure TryOuter()
    begin
        TryInner();
        Log += 'after inner;';
        Error('E outer');
    end;

    [TryFunction]
    procedure TryInner()
    begin
        Log += 'inner;';
        Error('E inner');
    end;

    [TryFunction]
    procedure TryOuterUsed()
    begin
        if not TryInner() then
            Log += 'inner caught;';
        Log += 'outer done;';
    end;

    [TryFunction]
    procedure TryRunCodeunit()
    begin
        Codeunit.Run(Codeunit::"Chk Err Cu");
        Log += 'after run;';
    end;

    [TryFunction]
    procedure TryRaiseEvent()
    begin
        OnProbe();
        Log += 'after event;';
    end;

    [TryFunction]
    procedure TryIface(I: Interface "Chk Iface"; var X: Integer)
    begin
        I.Work(X);
    end;

    [IntegrationEvent(false, false)]
    procedure OnProbe()
    begin
    end;

    procedure GetLog(): Text
    begin
        exit(Log);
    end;
}

codeunit 50178 "Chk Err Cu"
{
    trigger OnRun()
    var
        R: Record "Chk Find Row";
    begin
        R.Init();
        R.Id := 901;
        R.Insert();
        Error('E run');
    end;
}

codeunit 50179 "Chk Subscriber"
{
    EventSubscriberInstance = StaticAutomatic;

    [EventSubscriber(ObjectType::Codeunit, Codeunit::"Chk Try Helper", 'OnProbe', '', false, false)]
    local procedure HandleProbe()
    begin
        Error('E event');
    end;
}

codeunit 50180 "Chk Iface Impl" implements "Chk Iface"
{
    procedure Work(var X: Integer)
    begin
        X := 7;
        Error('E iface');
    end;
}

enum 50170 "Chk Color"
{
    Extensible = false;
    value(0; Red) { Caption = 'Red Cap'; }
    value(1; "Light Blue") { Caption = 'Light Blue Cap'; }
}


codeunit 50181 "Chk Err Only"
{
    trigger OnRun()
    begin
        Error('E only');
    end;
}
