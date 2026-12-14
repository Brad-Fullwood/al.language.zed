table 50100 Probe
{
    fields
    {
        field(1; ID; Integer) { }
        field(2; Choice; Boolean) { }
        field(3; LinkCode; Code[20])
        {
            TableRelation = if (Choice = const(true)) Customer
            else
            if (Choice = const(false)) Vendor;
        }
        /// <summary>Example</summary>
#if not CLEAN27
#pragma warning disable AS0086
#endif
        field(4; Tracking; Text[50])
        {
            Caption = 'if (A) else   B';
            TableRelation =
            if (Choice = const(true)) Customer
            else if (Choice = const(false)) Vendor
            // The rest are items.
            else
            Item;
            ValidateTableRelation = false;
        }
        field(5; Other; Code[20])
        {
            TableRelation = if (Choice = const(true)) Customer
#if not CLEAN27
            else
            if (Choice = const(false)) Vendor
#endif
            else
            if (ID = const(3)) Item;
            Caption = 'Other';
        }
    }
    keys
    {
        key(PK; ID) { }
    }

    trigger OnInsert()
    begin
        if Choice then
            Other := 'A'
        else
            if ID = 1 then
                Other := 'B';
        case ID of
            1:
                Other := 'A';
            // The code below goes with the old layout.
#if not CLEAN27
            2:
                Other := 'B';
#endif
        end;
    end;
}
