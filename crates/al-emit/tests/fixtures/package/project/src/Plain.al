/// <summary>In no namespace.</summary>
table 50105 Ledger
{
    Caption = 'Ledger', Comment = 'a & b', MaxLength = 20;
    fields
    {
        field(1; "Entry No."; Integer) { CaptionML = ENU = 'Entry', FRA = 'Ecriture'; }
        field(2; Amount; Decimal) { AutoFormatType = 1; }
        field(3; Kind; Option) { OptionMembers = " ",Red,"Dark Blue"; OptionCaption = ' ,Red,Dark blue'; }
        field(10; Total; Decimal)
        {
            FieldClass = FlowField;
            CalcFormula = sum(Ledger.Amount where(Kind = field(Kind), "Entry No." = filter(1 .. 10)));
        }
    }
    trigger OnInsert()
    var
        InsertedLbl: Label 'It''s <b>&"in"', Comment = '%1 = x';
    begin
        Message(InsertedLbl);
    end;
}
page 50105 Home { PageType = RoleCenter; }
page 50106 Ledgers
{
    PageType = List;
    Caption = 'Ledgers';
    SourceTable = Ledger;
    layout { area(Content) { repeater(Lines) { field(Amount; Rec.Amount) { ToolTip = 'The amount.'; } } } }
    views { view(Big) { Caption = 'Big'; Filters = where(Amount = filter(> 100)); } }
}
pageextension 50106 "Ledgers Ext" extends Ledgers
{
    layout { addlast(Lines) { field(Kind; Rec.Kind) { Caption = 'Kind'; } } modify(Amount) { Caption = 'Sum'; } }
    actions { addlast(Processing) { action(Post) { Caption = 'Post'; } } }
    var
        TempLedger: Record Ledger temporary;
        Seen: Boolean;
        OwnLbl: Label 'own';
}
profile Keeper { Caption = 'Keeper'; RoleCenter = Home; Customizations = Plain; }
profile Other { Caption = 'Other'; RoleCenter = Home; }
profileextension "Other Ext" extends Other { Enabled = false; Customizations = Slim; }
pagecustomization Plain customizes Ledgers { layout { modify(Amount) { Visible = false; } } }
pagecustomization Slim customizes Ledgers { views { addfirst { view(Small) { Caption = 'Small'; } } } }
