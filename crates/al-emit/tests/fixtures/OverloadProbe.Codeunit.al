codeunit 50101 "Overload Probe"
{
    procedure Probe(Value: Variant; Amount: Integer; Price: Decimal)
    begin
        Pick(true);
        Pair(true, 1);
        Cross(Amount, Amount);
        Mixed(true);

        Pick('valid');
        Pick(Price);
        Pair(true, 'valid');
        Cross(Amount, Price);
        Cross(Price, Amount);
        Mixed(true, false);
        Flexible(Value);
        Flexible(true);
        Message('%1 %2 %3', Amount, Price, Value);
        Promote(Amount);
        Narrow(1, 300);
    end;

    local procedure Pick(A: Integer) begin end;
    local procedure Pick(A: Text) begin end;
    local procedure Pair(A: Integer; B: Boolean) begin end;
    local procedure Pair(A: Boolean; B: Text) begin end;
    local procedure Cross(A: Integer; B: Decimal) begin end;
    local procedure Cross(A: Decimal; B: Integer) begin end;
    local procedure Mixed(A: Text) begin end;
    local procedure Mixed(A: Boolean; B: Boolean) begin end;
    local procedure Flexible(A: Integer) begin end;
    local procedure Flexible(A: Variant) begin end;
    local procedure Promote(A: Decimal) begin end;
    local procedure Promote(A: BigInteger) begin end;
    local procedure Narrow(A: Integer; B: Byte) begin end;
    local procedure Narrow(A: Byte; B: Integer) begin end;
}
