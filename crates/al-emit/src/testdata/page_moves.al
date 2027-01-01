page 50100 MoveCard
{
    PageType = Card;
    layout
    {
        area(Content)
        {
            group(Details)
            {
                field("First, Value"; Amount) { Caption = 'Test'; }
                field(SecondValue; Amount) { }
            }
            group(OtherGroup) { field(ThirdValue; Amount) { } }
        }
    }
    var
        Amount: Decimal;
}
pageextension 50101 MoveExt extends MoveCard
{
    layout
    {
        movefirst(othergroup; secondvalue, "first, value")
        moveafter(details; othergroup)
        modify(thirdvalue) { Visible = false; }
        addlast(content) { group(Extra) { } }
    }
}
