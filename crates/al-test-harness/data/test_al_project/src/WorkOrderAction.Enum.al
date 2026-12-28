namespace ALTest.WorkOrders;

/// <summary>The operation requested for a staged work order.</summary>
enum 50131 "Work Order Action"
{
    Extensible = true;

    value(0; " ")
    {
        Caption = ' ', Locked = true;
    }
    value(1; Precheck)
    {
        Caption = 'Precheck';
    }
    value(2; Post)
    {
        Caption = 'Post';
    }
}
