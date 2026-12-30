table 50100 Dispatch { fields { field(1; Code; Integer) {} } }
table 50101 Other { fields { field(1; Code; Integer) {} } }
page 50104 Card
{
    SourceTable = Dispatch;
    layout
    {
        area(Content)
        {
            field(Plain; O.Code) { }
            field(Commented; O. /* member */ Code) { }
            field(Unknown; Missing. /* member */ Code) { }
        }
    }
    var O: Record Other;
}
