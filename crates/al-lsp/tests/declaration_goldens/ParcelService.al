namespace Orchard.Dispatch;

interface "Parcel Service"
{
#if EXPRESS
    procedure RouteExpress(ParcelNo: Code[20]);
#else
    procedure "Route Parcel"(ParcelNo: Code[20]);
#endif
}
