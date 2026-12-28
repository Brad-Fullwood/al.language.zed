namespace ALTest.WorkOrders;

/// <summary>Provides access to the work order staging test objects.</summary>
permissionset 50130 "Work Order Test"
{
    Assignable = true;
    Caption = 'Work Order Test', MaxLength = 30;

    Permissions =
        table "Work Order Staging" = X,
        tabledata "Work Order Staging" = RIMD,
        codeunit "Work Order Helper" = X,
        codeunit "Work Order Post Task" = X,
        page "Work Order Staging List" = X,
        report "Work Order Process Staging" = X;
}
