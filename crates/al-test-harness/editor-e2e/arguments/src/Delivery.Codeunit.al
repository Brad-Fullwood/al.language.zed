codeunit 50110 "Delivery Review"
{
    procedure VerifyDelivery()
    var
        DeliveryAllowed: Boolean;
        InvoiceReady: Boolean;
        DeliveryDate: Date;
        Cust: Record Customer;
        Product: Record Item;
        ShippingMode: Option Standard,"Next Day","begin";
        Flags: List of [Boolean];
        CaptionText: Text;
        Parts: List of [Text];
        DeliverySeparator: Text;
        DeliveryColumn: Integer;
        Ref: RecordRef;
        Headers: HttpHeaders;
        Header: Text;
        HeaderValues: array[2] of Text;
        HeaderSecrets: array[4] of SecretText;
        HeaderMap: Dictionary of [Text, SecretText];
        Lines: array[3] of Text;
        Secured: List of [SecretText];
        Body: JsonObject;
        Secrets: Dictionary of [Text, SecretText];
        Result: SecretText;
    begin
        DeliveryAllowed := false;
        DeliveryDate := 0D;
        SetFlag(InvoiceReady);
        CheckFlag(false);
        Route(Cust, InvoiceReady);
        Route(true, Today());
        ReviewPosting(this.IsDelayed, 0D);
        Schedule(0D, DeliveryDate + 1);
        Schedule(false, DeliveryDate - Today());
        Schedule(0D, this.IssueDate() + /* working days */ 2);
        Schedule(false, StrLen(CaptionText));
        Cust.Validate("Prices Including VAT", /* enabled */ false);
        ChangeStage(Enum::"Delivery Stage"::Waiting);
        Product.Validate("Stockout Warning", Product."Stockout Warning"::No);
        Product.SetRange("Stockout Warning", Product."Stockout Warning"::Yes);
        ShippingMode := ShippingMode::Standard;
        if ShippingMode = ShippingMode::Standard then
            Message('Standard delivery');
        ChangeStage(Enum::"Delivery Stage"::"Shipped Today");
        Parts := CaptionText.Split('::', '📦', '#');
        Flags.AddRange(true, false, InvoiceReady, false);
        Ref.AddLoadFields(1, 2, 3, 4);
        InvoiceReady := Headers.GetValues(Header, Parts);
        InvoiceReady := Headers.GetSecretValues(Header, Secured);
        InvoiceReady := Body.WriteWithSecretsTo(Secrets, Result);
        CopyArray(Lines, Lines, 1);
        InvoiceReady := CaptionText.Split(Parts).Get(1).StartsWith('Gate');
        CheckFlag(InvoiceReady);
        CheckFlag(this.IsDelayed());
        CheckFlag(this.IsDelayed /* existing list */ ());
        CheckFlag(DeliveryAllowed);
        CheckFlag(Confirm(CaptionText));
        CheckFlag(not(this.IsDelayed()));
        CheckFlag(Confirm(/* destination */ CaptionText));
        CheckFlag(not(InvoiceReady));
    end;

    local procedure IsDelayed(): Boolean
    begin
        exit(false);
    end;

    local procedure IssueDate(): Date
    begin
        exit(Today());
    end;

    local procedure IsShipmentAddress(Address: Text): Boolean
    begin
        exit(Address <> '');
    end;

    local procedure IsShipmentLate(Delayed: Boolean): Boolean
    begin
        exit(Delayed);
    end;

    local procedure IsShipmentReady(): Boolean
    begin
        exit(true);
    end;

    local procedure "Meets ""Ready"" Criteria"(): Boolean
    begin
        exit(this.IsShipmentReady() and not this.IsDelayed());
    end;

    local procedure SetFlag(var Ready: Boolean)
    begin
        Ready := true;
    end;

    local procedure CheckFlag(Ready: Boolean)
    begin
        if Ready then
            Message('Ready to deliver');
    end;

    local procedure Route(Flag: Boolean; Due: Date)
    begin
    end;

    local procedure Route(Recipient: Record Customer; Allowed: Boolean)
    begin
    end;

    local procedure ReviewPosting(var Delayed: Boolean; Notify: Boolean)
    begin
    end;

    local procedure ReviewPosting(Delayed: Boolean; ShipDate: Date)
    begin
    end;

    local procedure Schedule(Allowed: Boolean; Days: Integer)
    begin
    end;

    local procedure Schedule(StartDate: Date; Due: Date)
    begin
    end;

    local procedure ChangeStage(Stage: Enum "Delivery Stage")
    begin
    end;

    var
        DeliveryAllowed: Date;
        DeliveryDate: Boolean;
}
