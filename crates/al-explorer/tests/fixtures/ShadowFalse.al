table 50100 Dispatch { fields { field(1; Qty; Integer) {} } }
table 50101 Other
{
    fields { field(1; Qty; Integer) {} }
    procedure Validate(N: Integer; V: Integer) begin end;
}
codeunit 50102 Factory { procedure Pick(I: Integer): Record Dispatch begin end; procedure Pick(T: Text): Record Other begin end; }
codeunit 50103 Writer
{
    procedure Probe(F: Codeunit Factory; I: Integer; T: Text; Qty: Integer)
    begin
        F.Pick(T).Validate(Qty, 1);
        F.Pick(I).Validate(Qty, 2);
    end;
}
