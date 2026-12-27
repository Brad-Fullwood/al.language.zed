namespace Orchard.Dispatch;

tableextension 50122 "Parcel Tracking" extends "Parcel Header"
{
    fields
    {
        field(50122; "Tracking No."; Code[20])
        {
            Caption = 'Tracking No.';
        }
        field(50123; "Delivery Status"; Enum "Parcel Status")
        {
            Caption = 'Delivery Status';
        }
    }
}
