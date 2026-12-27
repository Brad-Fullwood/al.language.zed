namespace Orchard.Dispatch;

codeunit 50120 "Parcel Router"
{
    procedure RouteParcel(ParcelNo: Code[20])
    begin
        CheckParcel(ParcelNo);
    end;

    local procedure CheckParcel(ParcelNo: Code[20])
    begin
        if ParcelNo = '' then
            Error('Missing parcel number.');
    end;
}
