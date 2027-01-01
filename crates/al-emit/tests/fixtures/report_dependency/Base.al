table 50100 Widget
{
    fields { field(1; Qty; Decimal) { } field(2; "Part No."; Code[20]) { } }
}
report 50100 WidgetReport
{
    ProcessingOnly = true;
    dataset
    {
        dataitem(Header; Widget)
        {
            dataitem(Detail; Widget) { column(Amount; Qty) { } }
        }
    }
}
