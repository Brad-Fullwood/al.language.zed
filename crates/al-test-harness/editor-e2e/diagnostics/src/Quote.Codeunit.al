codeunit 50101 Quote
{
    procedure Total(): Integer
    var
        Price: Codeunit Pricing;
    begin
        exit(Price.GetAmount());
    end;
}
