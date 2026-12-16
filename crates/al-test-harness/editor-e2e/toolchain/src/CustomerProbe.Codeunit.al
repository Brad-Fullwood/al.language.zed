codeunit 50100 "Customer Probe"
{
    procedure CheckCustomer()
    var
        CustomerRecord: Record Customer;
    begin
        CustomerRecord.SetRange("No.", '10000');
        CustomerRecord.MissingEditorMethod();
    end;
}
