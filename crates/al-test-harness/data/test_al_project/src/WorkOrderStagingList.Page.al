namespace ALTest.WorkOrders;

/// <summary>Shows staged work orders and starts processing.</summary>
page 50130 "Work Order Staging List"
{
    PageType = List;
    UsageCategory = Lists;
    ApplicationArea = All;
    SourceTable = "Work Order Staging";
    Caption = 'Work Order Staging List';

    layout
    {
        area(Content)
        {
            repeater(Group)
            {
                field("No."; Rec."No.")
                {
                    Caption = 'No.';
                }
                field(Description; Rec.Description)
                {
                    Caption = 'Description';
                }
                field(Amount; Rec.Amount)
                {
                    Caption = 'Amount';
                }
                field(Status; Rec.Status)
                {
                    Caption = 'Status';
                }
            }
        }
    }

    actions
    {
        area(Processing)
        {
            action(Process)
            {
                Caption = 'Process';
                Image = Process;
                ToolTip = 'Runs the precheck for staged work orders.';

                trigger OnAction()
                begin
                    this.ProcessReport.SetAction(this.ActionType::Precheck);
                end;
            }
        }
    }

    var
        ProcessReport: Report "Work Order Process Staging";
        ErrorMessageText: Text;
        RowStyle: Text;
        ActionType: Enum "Work Order Action";

    trigger OnAfterGetRecord()
    begin
        this.ErrorMessageText := CopyStr(Rec.Description, 1, MaxStrLen(this.ErrorMessageText));
        this.RowStyle := Format(Rec.SystemId);
        if Rec.Status = Rec.Status::Posted then
            this.RowStyle := Format(PageStyle::Favorable);
        if Rec."Journal Data".HasValue() then
            this.RowStyle := 'HasData';
    end;
}
