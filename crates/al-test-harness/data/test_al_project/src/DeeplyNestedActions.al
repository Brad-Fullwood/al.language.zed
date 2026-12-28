// Exercises nested action groups, part actions, and triggers.
pageextension 50101 "Sales Order Pageext" extends "Sales Order"
{
    actions
    {
        addafter(Approve)
        {
            group("Outer Group")
            {
                Caption = 'Outer Group';

                group("Middle Group")
                {
                    Caption = 'Middle Group';

                    group("Inner Group")
                    {
                        Caption = 'Inner Group';

                        action("Deep Action 1")
                        {
                            ApplicationArea = All;
                            Caption = 'Deep Action 1';
                            ToolTip = 'Shows the numbers from one to five.';
                            Image = Refresh;

                            trigger OnAction()
                            var
                                Result: Text;
                                Counter: Integer;
                            begin
                                for Counter := 1 to 5 do
                                    Result += Format(Counter);
                                Message('Deep action 1: %1', Result);
                            end;
                        }

                        action("Deep Action 2")
                        {
                            ApplicationArea = All;
                            Caption = 'Deep Action 2';
                            ToolTip = 'Shows three numbered items.';
                            Image = Calculate;

                            trigger OnAction()
                            var
                                Buffer: Text;
                                Idx: Integer;
                                ItemLbl: Label 'item %1; ', Comment = '%1 = item number';
                            begin
                                Idx := 0;
                                while Idx < 3 do begin
                                    Buffer := Buffer + StrSubstNo(ItemLbl, Idx);
                                    Idx := Idx + 1;
                                end;
                                Message(Buffer);
                            end;
                        }
                    }
                }
            }
        }

        addlast(Promoted)
        {
            actionref("Deep Action 1 Ref"; "Deep Action 1") { }
        }

        addlast(Processing)
        {
            group("Processing Extras")
            {
                Caption = 'Processing Extras';

                action(LongRunningProcess)
                {
                    ApplicationArea = All;
                    Caption = 'Long Running Process';
                    ToolTip = 'Calculates the total customer balance in local currency.';
                    Image = Calculate;
                    InFooterBar = true;

                    trigger OnAction()
                    var
                        Customer: Record Customer;
                        Total: Decimal;
                        Count: Integer;
                    begin
                        Customer.SetLoadFields("No.");
                        Customer.SetAutoCalcFields("Balance (LCY)");
                        if Customer.FindSet() then
                            repeat
                                Total += Customer."Balance (LCY)";
                                Count += 1;
                            until Customer.Next() = 0;
                        Message('Total %1 over %2 customers', Total, Count);
                    end;
                }
            }
        }
    }

    trigger OnOpenPage()
    var
        UserSetup: Record "User Setup";
    begin
        if UserSetup.Get(UserId()) then
            CurrPage.Caption(UserSetup."Salespers./Purch. Code");
    end;
}
