codeunit 50102 Invoice
{
    procedure Total(): Integer
    var
        Price: Codeunit Pricing;
    begin
        exit(Price.GetAmount());
    end;
}
