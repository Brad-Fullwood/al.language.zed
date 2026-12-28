// Synthetic arithmetic only. Standard Round supplies currency rounding without setup.
codeunit 50100 Probe
{
    procedure Score(Quantity: Decimal; UnitPrice: Decimal; Discount: Decimal): Decimal
    var
        PrivateSubtotal: Decimal;
    begin
        PrivateSubtotal := Quantity * UnitPrice;
        exit(Round(nEt(PrivateSubtotal, Discount) + Tax(Net(PrivateSubtotal, Discount)), 0.01));
    end;

    local procedure Net(Amount: Decimal; Discount: Decimal): Decimal
    var
        PrivateSubtotal: Decimal;
    begin
        if Discount >= 100 then
            exit(0);
        PrivateSubtotal := Amount * (1 - Discount / 100);
        exit(PrivateSubtotal);
    end;

    local procedure Tax(Amount: Decimal): Decimal
    begin
        Amount *= 0.175;
        exit(Amount);
    end;
}
