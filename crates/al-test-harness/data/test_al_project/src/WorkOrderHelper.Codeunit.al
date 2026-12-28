namespace ALTest.WorkOrders;

/// <summary>Checks and schedules staged work orders.</summary>
codeunit 50130 "Work Order Helper"
{
    Permissions = tabledata "Work Order Staging" = rm;

    /// <summary>Checks whether prechecks are currently enabled for the workspace.</summary>
    /// <returns>True when the precheck is available.</returns>
    procedure Precheck(): Boolean
    begin
        exit(this.InternalHelper() <> '');
    end;

    /// <summary>Runs the precheck validation for a single staging record.</summary>
    /// <param name="Staging">The work order to check.</param>
    /// <returns>True for a positive amount.</returns>
    procedure PrecheckRecord(var Staging: Record "Work Order Staging"): Boolean
    begin
        exit(Staging.Amount > 0);
    end;

    /// <summary>Schedules the post of a work order staging record.</summary>
    /// <param name="Staging">The work order to schedule.</param>
    procedure SchedulePost(var Staging: Record "Work Order Staging")
    begin
        Staging.Validate(Status, Staging.Status::Posting);
        Staging.Modify(true);
    end;

    /// <summary>Checks all staged work orders before scheduling them.</summary>
    procedure ProcessAllStaging()
    var
        Staging: Record "Work Order Staging";
    begin
        if Staging.FindSet(false) then
            repeat
                if this.PrecheckRecord(Staging) then
                    this.SchedulePost(Staging);
            until Staging.Next() = 0;
    end;

    /// <summary>Counts the staging table fields.</summary>
    /// <returns>The number of fields.</returns>
    procedure CountFields(): Integer
    var
        RecRef: RecordRef;
    begin
        RecRef.Open(Database::"Work Order Staging");
        exit(RecRef.FieldCount());
    end;

    local procedure InternalHelper(): Text
    begin
        exit('internal');
    end;
}
