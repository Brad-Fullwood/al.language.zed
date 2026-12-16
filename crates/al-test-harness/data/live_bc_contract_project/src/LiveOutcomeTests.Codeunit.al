// Each test here has one fixed outcome. The live contract and the probes of
// the test runner hub select them by name.
codeunit 98103 "Live Outcome Tests"
{
    Subtype = Test;

    [Test]
    procedure Passes()
    var
        Client: HttpClient;
        Total: Integer;
    begin
        Total := 40;
        Total += 2;
        Client.Clear(); // LIVE_BC_STABLE_STATE
    end;

    [Test]
    procedure FailsOnPurpose()
    var
        Client: HttpClient;
        Total: Integer;
    begin
        Total := 41;
        Client.Clear();
        if Total <> 42 then
            Error('Expected 42, got %1.', Total);
    end;

    // A new value in every run, so a replay of a capture differs.
    [Test]
    procedure ReadsANewValue()
    var
        Client: HttpClient;
        NewValue: Text;
    begin
        NewValue := Format(CreateGuid());
        Client.Clear(); // LIVE_BC_CHANGING_STATE
    end;

    // Outlives the timeout and the cancellation the contract applies.
    [Test]
    procedure TakesAMinute()
    var
        Client: HttpClient;
        Counter: Integer;
    begin
        Client.Clear();
        for Counter := 1 to 60 do
            Sleep(1000);
    end;
}
