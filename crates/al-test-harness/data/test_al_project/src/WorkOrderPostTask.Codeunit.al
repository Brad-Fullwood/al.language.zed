namespace ALTest.WorkOrders;

/// <summary>Processes a staged work order in a background task.</summary>
codeunit 50131 "Work Order Post Task"
{
    TableNo = "Work Order Staging";
    Permissions = tabledata "Work Order Staging" = m;

    trigger OnRun()
    begin
        this.PostOrder(Rec);
    end;

    /// <summary>Checks a work order and records any failure.</summary>
    /// <param name="Staging">The staging record to process.</param>
    procedure PostOrder(var Staging: Record "Work Order Staging")
    var
        ErrorText: Text;
    begin
        if Staging.Status <> Staging.Status::Posted then
            exit;

        Staging.SetRange(Status, Staging.Status::Posted);
        if not this.InsertJournalLine(Staging, ErrorText, 0) then
            this.MarkStagingFailed(Staging, ErrorText);
    end;

    /// <summary>Checks the input for a journal line.</summary>
    /// <param name="Staging">The staging record to process.</param>
    /// <param name="ErrorText">The error message if the line is invalid.</param>
    /// <param name="PostedEntryNo">The previous entry number.</param>
    /// <returns>True if the line is valid.</returns>
    procedure InsertJournalLine(var Staging: Record "Work Order Staging"; var ErrorText: Text; PostedEntryNo: Integer): Boolean
    var
        LocalCounter: Integer;
    begin
        LocalCounter := PostedEntryNo + 1;
        if (LocalCounter < 1) or (Staging.Amount = 0) then begin
            ErrorText := 'Amount must not be zero';
            exit(false);
        end;
        exit(true);
    end;

    /// <summary>Marks the work order as failed.</summary>
    /// <param name="Staging">The staging record to process.</param>
    /// <param name="ErrorText">The message returned by the journal check.</param>
    procedure MarkStagingFailed(var Staging: Record "Work Order Staging"; ErrorText: Text)
    begin
        Staging.Validate(Status, Staging.Status::Failed);
        ErrorText := GetLastErrorText();
        Staging.Modify(true);
    end;

    /// <summary>Schedules a background check for the work order.</summary>
    /// <param name="Staging">The staging record to process.</param>
    procedure ScheduleBackgroundTask(var Staging: Record "Work Order Staging")
    var
        TaskId: Guid;
    begin
        TaskId := TaskScheduler.CreateTask(
            Codeunit::"Work Order Post Task",
            0,
            true,
            CompanyName(),
            CurrentDateTime(),
            Staging.RecordId());
    end;
}
