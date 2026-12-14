/// <summary>
/// A table and its summary.
/// </summary>
table 50100 "Probe Table"
{
    Caption = 'Probe';
    DataClassification = CustomerContent;

    fields
    {
        /// <summary>Number field.</summary>
        field(1; "No."; Code[20])
        {
            Caption = 'No.';
        }
        field(2; Kind; Option)
        {
            Caption = 'Kind';
            OptionMembers = First,"Second Two";
            OptionCaption = 'First,Second';
        }
    }
    keys
    {
        key(PK; "No.") { }
    }
}
