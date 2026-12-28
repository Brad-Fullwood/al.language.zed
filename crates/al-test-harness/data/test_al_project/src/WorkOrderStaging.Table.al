namespace ALTest.WorkOrders;

/// <summary>Stores a work order until it can be processed.</summary>
table 50130 "Work Order Staging"
{
    Caption = 'Work Order Staging';
    DrillDownPageId = "Work Order Staging List";
    LookupPageId = "Work Order Staging List";
    DataClassification = CustomerContent;

    fields
    {
        field(1; "No."; Code[20])
        {
            Caption = 'No.';
            ToolTip = 'Specifies the work order number.';
            NotBlank = true;

            trigger OnValidate()
            var
                MissingNumberErr: Label 'No. must not be empty';
            begin
                if "No." = '' then
                    Error(MissingNumberErr);
            end;
        }
        field(2; Description; Text[100])
        {
            Caption = 'Description';
            ToolTip = 'Specifies the work order description.';
        }
        field(3; Status; Enum "Work Order Status")
        {
            Caption = 'Status';
            ToolTip = 'Specifies the current processing state.';
        }
        field(4; "Journal Data"; Blob)
        {
            Caption = 'Journal Data';
        }
        field(5; Amount; Decimal)
        {
            Caption = 'Amount';
            ToolTip = 'Specifies the amount staged for processing.';
        }
    }

    keys
    {
        key(PK; "No.")
        {
            Clustered = true;
        }
    }

    /// <summary>Reads the journal data from this staging record.</summary>
    /// <returns>The journal data as JSON.</returns>
    procedure GetJournalData(): Text
    var
        InStream: InStream;
        JsonObj: JsonObject;
        Result: Text;
    begin
        this.CalcFields("Journal Data");
        "Journal Data".CreateInStream(InStream, TextEncoding::UTF8);
        InStream.ReadText(Result);
        JsonObj.ReadFrom(Result);
        exit(Result);
    end;
}
