page 98102 "Live Work API"
{
    PageType = API;
    APIPublisher = 'alzed';
    APIGroup = 'contract';
    APIVersion = 'v1.0';
    EntityName = 'liveWorkItem';
    EntitySetName = 'liveWork';
    SourceTable = Integer;
    SourceTableView = where(Number = filter(1 .. 10000));
    ODataKeyFields = Number;
    Editable = false;

    layout
    {
        area(Content)
        {
            repeater(Rows)
            {
                field(number; Rec.Number)
                {
                }
            }
        }
    }

    // Runs a loop for every row, so $top sets how long one request takes.
    trigger OnAfterGetRecord()
    var
        Counter: Integer;
        Total: Integer;
    begin
        for Counter := 1 to 200000 do
            Total += Counter mod 7;
    end;
}
