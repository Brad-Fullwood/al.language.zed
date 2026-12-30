table 50100 Dispatch { fields { field(1; Qty; Integer) {} } }
table 50101 Other { fields { field(1; Qty; Integer) {} } }
codeunit 50102 Factory { procedure Pick(I: Integer): Record Dispatch begin end; procedure Pick(T: Text): Record Other begin end; }
table 50104 Ambient
{
    fields { field(1; Qty; Integer) { } }
    procedure Probe(F: Codeunit Factory; I: Integer; T: Text)
    begin
        F.Pick(I).ModifyAll(Qty, 2);
        F.Pick(T).Validate(Qty, 1);
        F.Pick(Missing).Validate(Qty, 3);
    end;
}
