page 50100 MoveCard
{
    PageType = Card;
    actions
    {
        area(Processing)
        {
            group(Details)
            {
                action("First, Value") { Caption = 'Test'; }
                action(SecondValue) { }
                group(Nested) { action(ThirdValue) { } }
            }
            group(OtherGroup) { action(FourthValue) { } }
            action(LastValue) { }
        }
    }
}
pageextension 50101 MoveExt extends MoveCard
{
    actions
    {
        movefirst(othergroup; secondvalue, "first, value")
        movelast(processing; nested)
        moveafter(details; othergroup)
        movebefore(lastvalue; thirdvalue, fourthvalue)
        addbefore("first, value") { action(BeforeItem) { } }
        addafter(nested) { action(AfterItem) { } }
        addfirst(othergroup) { action(FirstItem) { } }
        modify(thirdvalue) { Visible = false; }
        addlast(processing) { action(Extra) { } }
    }
}
