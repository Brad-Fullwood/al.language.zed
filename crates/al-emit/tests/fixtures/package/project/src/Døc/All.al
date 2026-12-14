namespace Contoso.Documented;

/// <summary>Tab.</summary>
table 50110 "Doc Tab.A"
{
    /// <summary>prop.</summary>
    Caption = 'x';
    fields
    {
        /// <summary>F1.</summary>
        field(1; "No."; Code[20])
        {
            /// <summary>Trigger.</summary>
            trigger OnValidate()
            begin
            end;
        }
        // plain
        /// <summary>F2.</summary>
        // plain after
        field(2; Kind; Enum "Doc Kind") { }
        /// <summary>Opt.</summary>
        field(3; Opt; Option) { OptionMembers = A,B; }
        /// <summary>Blob.</summary>
        field(4; Bl; Blob) { }
        /// <summary>Last one.</summary>
        field(5; D; Decimal) { }
    }
    keys
    {
        /// <summary>PK.</summary>
        key(PK; "No.") { Clustered = true; }
    }
    fieldgroups
    {
        /// <summary>DD.</summary>
        fieldgroup(DropDown; "No.", Kind) { }
    }
    /// <summary>Insert.</summary>
    trigger OnInsert()
    begin
    end;

    /// <summary>V1.</summary>
    var
        /// <summary>V2.</summary>
        A, B: Integer;
        /// <summary>V3.</summary>
        L: Label 'x';

    /// <summary>P1.</summary>
    procedure P1(var R: Record "Doc Tab.A" temporary; C: Codeunit "Doc Cu"; E: Enum "Doc Kind"; J: JsonObject; T: Text[30]): Code[10]
    begin
    end;

    /** <summary>Old style.</summary> */
    procedure P2(Arr: array[3, 4] of Text[5]; Ar1: array[3] of Integer; Li: List of [Text[20]]; Di: Dictionary of [Integer, List of [Text]]; I: Interface "IDoc"; Cust: Record Cust; Rr: RecordRef; O: Option a,b; Rid: RecordId): List of [Integer]
    begin
    end;

    /**
     * <summary>
     * Multi star.
     * </summary>
     */
    [Obsolete('x', '1')]
    internal procedure P3()
    begin
    end;

    /// <summary>Broken &.</summary>
    procedure P4()
    begin
    end;

    /// <summary>One.</summary>

    /// <remarks>Two.</remarks>
    procedure P5() Named: Boolean
    begin
    end;

    /// <summary>Lost.</summary>
    // between
    /// <remarks>Kept.</remarks>
    procedure P6() /// same line
    begin
    end; /// <summary>trailing</summary>
    procedure P7()
    begin
    end;

    ///<summary>No space.</summary>
    /// <remarks>mixed</remarks>
    procedure P8()
    begin
    end;

    [NonDebuggable]
    /// <summary>After attribute.</summary>
    procedure P9()
    begin
    end;

    #region x
    /// <summary>In region.</summary>
    procedure P10()
    begin
    end;
    #endregion
    /// <summary>Before region.</summary>
    #region y
    procedure P11()
    begin
    end;
    #endregion

    //// <summary>Four.</summary>
    procedure P12()
    begin
    end;

    /// plain text only
    procedure P13()
    begin
    end;

    ///
    procedure P14()
    begin
    end;

    /// <summary>Quote "x" 'y'.</summary>
    procedure "P.1<a>"("a b": Integer)
    begin
    end;
    /// <summary>Event.</summary>
    [IntegrationEvent(false, false)]
    local procedure OnX(var A: Boolean)
    begin
    end;
    /// dangling
}

/// <summary>En.</summary>
enum 50100 "Doc Kind" implements IDoc
{
    /// <summary>Zero.</summary>
    value(0; " ") { Implementation = IDoc = "Doc Cu"; }
    /// <summary>One.</summary>
    value(1; "One & ""two""") { Implementation = IDoc = "Doc Cu"; }
}
/// <summary>I.</summary>
interface IDoc
{
    /// <summary>Z.</summary>
    procedure Zed()
    /// <summary>A.</summary>
    procedure Alp(): Integer
}
/// <summary>Cu.</summary>
codeunit 50100 "Doc Cu" implements IDoc
{
    /// <summary>Run.</summary>
    trigger OnRun()
    begin
    end;
    /// <summary>G.</summary>
    var
        G: Record "Doc Tab.A" temporary;
        /// <summary>H.</summary>
        H: Integer;
    /// <summary>Z.</summary>
    procedure Zed()
    var
        /// <summary>Loc.</summary>
        Loc: Integer;
    begin
    end;
    /// <summary>A.</summary>
    procedure Alp(): Integer
    begin
    end;
}
/// <summary>Pg.</summary>
page 50100 "Doc Page"
{
    SourceTable = Cust; PageType = List;
    layout
    {
        /// <summary>Area.</summary>
        area(Content)
        {
            /// <summary>Rep.</summary>
            group(Rep)
            {
                /// <summary>Fld.</summary>
                field("No."; Rec."No.") { }
                /// <summary>Grp.</summary>
                group(Inner)
                {
                    /// <summary>Nm.</summary>
                    field(Name; Rec.Name) { }
                }
            }
            /// <summary>Part.</summary>
            part(Pt; "Doc Part") { }
        }
    }
    actions
    {
        /// <summary>AArea.</summary>
        area(Processing)
        {
            /// <summary>AGrp.</summary>
            group(G)
            {
                /// <summary>Act.</summary>
                action("Do It") { }
            }
        }
        /// <summary>Prom.</summary>
        area(Promoted)
        {
            /// <summary>Ref.</summary>
            actionref(DoRef; "Do It") { }
        }
    }
    views
    {
        /// <summary>Vw.</summary>
        view(Vw) { }
    }
    /// <summary>Proc.</summary>
    procedure Px()
    begin
    end;
    /// <summary>Var.</summary>
    var
        X: Integer;
}
/// <summary>Part pg.</summary>
page 50101 "Doc Part"
{
    PageType = ListPart;
    SourceTable = Cust;
    layout { area(Content) { field(N2; Rec."No.") { } } }
}
/// <summary>PE.</summary>
pageextension 50100 "Doc PE" extends "Cust List"
{
    layout
    {
        /// <summary>AddLast.</summary>
        addlast(Content)
        {
            /// <summary>Af.</summary>
            field(Af; Rec.Name) { }
            /// <summary>PEG.</summary>
            group(PEG)
            {
                /// <summary>Af2.</summary>
                field(Af2; Rec.Name) { }
            }
        }
        /// <summary>Mod.</summary>
        modify(Name) { Visible = false; }
    }
    actions
    {
        modify(Stay) { Visible = false; }
        addlast(Processing)
        {
            /// <summary>PEA.</summary>
            action(PEA) { }
        }
    }
    views
    {
        addlast
        {
            /// <summary>PEV.</summary>
            view(PEV) { }
        }
    }
    /// <summary>PEP.</summary>
    procedure PEP()
    begin
    end;
    var
        /// <summary>PEX.</summary>
        PEX: Integer;
}
/// <summary>TE.</summary>
tableextension 50100 "Doc TE" extends Cust
{
    fields
    {
        /// <summary>TF.</summary>
        field(50100; TF; Integer) { }
        /// <summary>TM.</summary>
        modify(Name) { Caption = 'q'; }
    }
    keys
    {
        /// <summary>TK.</summary>
        key(TK; TF) { }
    }
}
/// <summary>Qry.</summary>
query 50100 "Doc Qry"
{
    elements
    {
        /// <summary>D1.</summary>
        dataitem(D1; Cust)
        {
            /// <summary>C1.</summary>
            column(C1; "No.") { }
            /// <summary>Fl.</summary>
            filter(Fl; Name) { }
            /// <summary>D2.</summary>
            dataitem(D2; "Doc Tab.A")
            {
                DataItemLink = "No." = D1."No.";
                /// <summary>C2.</summary>
                column(C2; Kind) { }
            }
        }
    }
    /// <summary>QP.</summary>
    procedure QP()
    begin
    end;
}
/// <summary>Rp.</summary>
report 50100 "Doc Rp"
{
    dataset
    {
        /// <summary>RD.</summary>
        dataitem(RD; Cust)
        {
            /// <summary>RC.</summary>
            column(RC; "No.") { }
        }
    }
    requestpage
    {
        layout
        {
            area(Content)
            {
                /// <summary>RF.</summary>
                field(RF; X) { ApplicationArea = All; }
            }
        }
        actions
        {
            area(Processing)
            {
                /// <summary>RA.</summary>
                action(RA) { }
            }
        }
        /// <summary>RpP.</summary>
        procedure RpP()
        begin
        end;
    }
    labels
    {
        /// <summary>RL.</summary>
        RL = 'lab';
    }
    /// <summary>X.</summary>
    var
        X: Integer;
}
/// <summary>XP.</summary>
xmlport 50100 "Doc Xp"
{
    schema
    {
        /// <summary>Rt.</summary>
        textelement(Rt)
        {
            /// <summary>Te.</summary>
            tableelement(Te; Cust)
            {
                /// <summary>Fe.</summary>
                fieldelement(Fe; Te."No.") { }
            }
        }
    }
}
/// <summary>PS.</summary>
permissionset 50100 "Doc PS" { Assignable = true; Permissions = codeunit "Doc Cu" = X, tabledata Cust = RIMD; }
/// <summary>Prof.</summary>
profile DocProf { Caption = 'p'; RoleCenter = "Doc RC"; Customizations = DocPC; }
/// <summary>PC.</summary>
pagecustomization DocPC customizes "Cust List"
{
    layout { modify(Name) { Visible = false; } }
    actions { modify(Stay) { Visible = false; } }
}
/// <summary>EE.</summary>
enumextension 50100 "Doc EE" extends "Doc Kind2"
{
    /// <summary>EV.</summary>
    value(5; EV) { }
}
enum 50101 "Doc Kind2" { Extensible = true; value(0; z) { } }
page 50102 "Doc RC" { PageType = RoleCenter; }
table 50103 Cust
{
    Caption = 'Cust';
    fields
    {
        field(1; "No."; Code[20]) { }
        field(2; Name; Text[100]) { }
    }
}
page 50103 "Cust List"
{
    PageType = List;
    SourceTable = Cust;
    layout
    {
        area(Content)
        {
            repeater(Lines)
            {
                field(Name; Rec.Name) { }
            }
        }
        area(FactBoxes)
        {
            systempart(Notes; Notes) { }
            systempart(Links; Links) { Visible = false; }
            part(Sub; "Doc Part") { SubPageLink = "No." = field("No."); }
        }
    }
    actions
    {
        area(Processing)
        {
            action(Stay) { }
        }
    }
}
