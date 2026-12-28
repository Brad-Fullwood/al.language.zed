namespace ALTest.WorkOrders;

/// <summary>The current state of a staged work order.</summary>
enum 50130 "Work Order Status"
{
    Extensible = true;

    value(0; " ")
    {
        Caption = ' ', Locked = true;
    }
    value(1; Pending)
    {
        Caption = 'Pending';
    }
    value(2; Precheck)
    {
        Caption = 'Precheck';
    }
    value(3; Posting)
    {
        Caption = 'Posting';
    }
    value(4; Posted)
    {
        Caption = 'Posted';
    }
    value(5; Failed)
    {
        Caption = 'Failed';
    }
}
