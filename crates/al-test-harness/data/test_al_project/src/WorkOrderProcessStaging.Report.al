namespace ALTest.WorkOrders;

/// <summary>Processes work orders selected from staging.</summary>
report 50130 "Work Order Process Staging"
{
    Permissions = tabledata "Work Order Staging" = r;
    UsageCategory = ReportsAndAnalysis;
    ApplicationArea = All;
    DefaultLayout = Word;

    dataset
    {
        dataitem(Staging; "Work Order Staging")
        {
            column(No; "No.") { }
            column(Description; Description) { }
            column(Status; Status) { }

            trigger OnAfterGetRecord()
            begin
                if Staging.Status = Staging.Status::Pending then
                    this.Helper.SchedulePost(Staging);
                this.PostTask.PostOrder(Staging);
            end;
        }
    }

    var
        StagingRec: Record "Work Order Staging";
        Helper: Codeunit "Work Order Helper";
        PostTask: Codeunit "Work Order Post Task";
        ActionType: Enum "Work Order Action";

    /// <summary>Selects the operation to run.</summary>
    /// <param name="NewAction">The operation for this report.</param>
    procedure SetAction(NewAction: Enum "Work Order Action")
    begin
        this.ActionType := NewAction;
    end;

    /// <summary>Checks journal data before posting the current work order.</summary>
    procedure ProcessStagingRec()
    var
        Dummy: Text;
    begin
        Dummy := this.StagingRec.GetJournalData();
        if this.Helper.PrecheckRecord(this.StagingRec) then
            if this.StagingRec.Status = this.StagingRec.Status::Posting then
                this.PostTask.PostOrder(this.StagingRec);
    end;
}
