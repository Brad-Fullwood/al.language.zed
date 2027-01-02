page 50100 RemoteCard
{
    PageType = Card;
    layout
    {
        area(Content)
        {
            group(Details) { field(MyValue; Amount) { Caption = 'Amount'; } }
            group(OtherGroup) { }
        }
    }
    actions
    {
        area(Processing)
        {
            group(Operations) { action(RunNow) { } action(RunLater) { } }
        }
    }
    var
        Amount: Decimal;
}
