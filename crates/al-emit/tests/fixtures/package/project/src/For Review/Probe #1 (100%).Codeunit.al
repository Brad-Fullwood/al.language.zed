codeunit 50101 "Probe Mgt."
{
    /// <summary>
    /// Returns the label.
    /// </summary>
    /// <param name="Rec">The record.</param>
    /// <param name="Other">Other <b>one</b>.</param>
    /// <returns>The text.</returns>
    /// <remarks>Remark.</remarks>
    procedure GetLabel(var Rec: Record "Probe Table" temporary; Other: Integer): Text
    var
        ProbeLbl: Label 'Probe %1', Comment = '%1 = number';
    begin
        exit(StrSubstNo(ProbeLbl, Rec."No."));
    end;

    /// <summary>Overload.</summary>
    procedure GetLabel(Value: Text[50]; Values: List of [Text]; Opt: Option A,"B C"): Boolean
    begin
        exit(false);
    end;

    /// <summary>Internal one.</summary>
    internal procedure Hidden()
    begin
    end;

    /// <summary>Local one.</summary>
    local procedure Mine()
    begin
    end;

    /// <summary>An event.</summary>
    [IntegrationEvent(false, false)]
    local procedure OnThing(var IsHandled: Boolean)
    begin
    end;

    var
        /// <summary>A documented global.</summary>
        TempRec: Record "Probe Table" temporary;
        /// <summary>Protected one.</summary>
        GlobalLbl: Label 'Global text', Locked = true;
}
