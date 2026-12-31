#!/usr/bin/env bash
# Runs inside the disposable Zed compositor only. Use the real editor for
# every edit and prove what it inserted from the source saved by Ctrl-S.
set -euo pipefail
file=/tmp/proj/$OPEN_FILE
log=/out/artifact-accept.log
expected=/out/artifact-expected.al
test -n "$AL_TOOL_PATH"
test -s "$file"
test -s /tmp/control.app
test -s /out/artifact-compiler.txt
if grep -q 'error AL' /out/artifact-compiler.txt; then exit 1; fi
cp "$file" /out/artifact-initial.al
cp "$file" "$expected"
trap 'cp "$file" /out/artifact-saved.al' EXIT
check=0
replace_value() {
    local tag=$1 call=$2 old=$3 prefix=$4 want=$5 suffix=${6:-');'}
    local line steps=() back=() mark=() i
    line=$(grep -Fnx "        $call$old$suffix" "$file" | cut -d : -f1)
    [[ $line =~ ^[0-9]+$ ]]
    # Verify the entire buffer, including the neighbouring calls, quotes
    # and indentation. A stray Enter can still leave valid AL on disk.
    awk -v target="$line" -v replacement="        $call$want$suffix" \
        'NR == target { $0 = replacement } { print }' "$expected" > /tmp/next.al
    cp /tmp/next.al "$expected"
    for ((i=1; i<line; ++i)); do steps+=(-k Down); done
    for ((i=0; i<${#suffix}; ++i)); do back+=(-k Left); done
    for ((i=0; i<${#old}; ++i)); do mark+=(-k Left); done
    wtype -k Escape -M ctrl -k Home -m ctrl
    sleep .25
    wtype "${steps[@]}" -k End "${back[@]}"
    sleep .2
    wtype -M shift "${mark[@]}" -m shift
    sleep .2
    wtype -k BackSpace
    sleep .4
    wtype -d 85 "$prefix"
    sleep 1.2
    grim "/out/shot-$tag.png"
    wtype -k Return
    sleep .4
    wtype -M ctrl -k s -m ctrl
    for ((i=0; i<50; ++i)); do
        cmp -s "$expected" "$file" && break
        sleep .1
    done
    if ! cmp -s "$expected" "$file"; then
        echo "FAIL $tag expected $call$want$suffix, saved $(sed -n "${line}p" "$file")" | tee -a "$log"
        diff -u "$expected" "$file" | tee -a "$log" || true
        grim "/out/shot-$tag-failure.png"
        # Further input positions are no longer reliable after a mismatch.
        exit 1
    else
        echo "PASS $tag $call$want$suffix" | tee -a "$log"
    fi
}
case "$OPEN_FILE" in
src/RouteHeader.Table.al)
    # Keep editing the line saved by the previous acceptance. The local
    # Status hides the table field and has a different set of options.
    replace_value designator 'SetRange(' '"Previous Status"' '"Sta' 'Rec.Status' ', "Previous Status"::Draft);'
    replace_value qualified 'SetRange(Rec.Status, ' '"Previous Status"::Draft' '"On' 'Rec.Status::"On Hold"'
    replace_value keyword 'Rec.Validate(Status, ' 'Rec.Status::Draft' 'be' 'Rec.Status::"begin"'
    replace_value local 'Status := ' 'Status::Standard' 'Ex' 'Status::Express' ';'
    replace_value scoped 'Rec.Status := Rec.Status::' 'Draft' '"On' '"On Hold"' ';'
    replace_value ordinal 'SendBy(' '0' '"Ne' '2'
    replace_value indexed 'Rows[1].Status := ' '0' 'be' '2' ';'
    replace_value returned 'Rec."Previous Status" := ReadRoute().Status::' 'Draft' '"On' '"On Hold"' ';'
    ;;
src/Delivery.Codeunit.al)
# The two globals have the opposite types to the locals of the same name.
replace_value globalflag 'DeliveryAllowed := ' false 'this.Del' 'this.DeliveryDate' ';'
replace_value globaldate 'DeliveryDate := ' 0D 'this.Del' 'this.DeliveryAllowed' ';'
replace_value writable 'SetFlag(' 'InvoiceReady' 'Del' 'DeliveryAllowed'
replace_value literal 'CheckFlag(' 'false' 'tr' 'true'
replace_value customer 'Route(Cust, ' 'InvoiceReady' 'Del' 'DeliveryAllowed'
replace_value date 'Route(true, ' 'Today()' 'Del' 'DeliveryDate'
# Even without parentheses this.IsDelayed is a call, so it cannot be
# passed by reference. Then replace the method and check the added ().
replace_value byvalue 'ReviewPosting(this.IsDelayed, ' '0D' 'Del' 'DeliveryDate'
replace_value bycall 'ReviewPosting(this.' IsDelayed IsShipmentR 'IsShipmentReady()' ', DeliveryDate);'
# Select the first argument only. The expression beyond the comma selects
# the overload, even when an inner call has its own parentheses.
replace_value offset 'Schedule(' '0D' 'Del' 'DeliveryDate' ', DeliveryDate + 1);'
replace_value elapsed 'Schedule(' 'false' 'Del' 'DeliveryAllowed' ', DeliveryDate - Today());'
replace_value nested 'Schedule(' '0D' 'Del' 'DeliveryDate' ', this.IssueDate() + /* working days */ 2);'
replace_value length 'Schedule(' 'false' 'Del' 'DeliveryAllowed' ', StrLen(CaptionText));'
replace_value field 'Cust.Validate("Prices Including VAT", /* enabled */ ' 'false' 'Inv' 'InvoiceReady'
replace_value reserved 'ChangeStage(' 'Enum::"Delivery Stage"::"Shipped Today"' 'beg' 'Enum::"Delivery Stage"::"begin"'
replace_value stage 'ChangeStage(' 'Enum::"Delivery Stage"::Waiting' '"Shi' 'Enum::"Delivery Stage"::"Shipped Today"'
# Insert a full field value, then complete only the member after ::.
replace_value option 'Product.Validate("Stockout Warning", ' 'Product."Stockout Warning"::No' 'Ye' 'Product."Stockout Warning"::Yes'
replace_value member 'Product.SetRange("Stockout Warning", Product."Stockout Warning"::' 'Yes' 'No' 'No'
replace_value localmode 'ShippingMode := ' 'ShippingMode::Standard' '"Nex' 'ShippingMode::"Next Day"' ';'
# The same prefix must now select Text, Boolean and Integer respectively.
replace_value separators "Parts := CaptionText.Split('::', '📦', " "'#'" 'Del' 'DeliverySeparator'
replace_value flags 'Flags.AddRange(true, false, InvoiceReady, ' 'false' 'Del' 'DeliveryAllowed'
replace_value columns 'Ref.AddLoadFields(1, 2, 3, ' '4' 'Del' 'DeliveryColumn'
# Header is a shorter exact-prefix match. None of these slots accepts Text.
replace_value strings 'InvoiceReady := Headers.GetValues(Header, ' Parts Hea HeaderValues
replace_value secrets 'InvoiceReady := Headers.GetSecretValues(Header, ' Secured Hea HeaderSecrets
replace_value dictionary 'InvoiceReady := Body.WriteWithSecretsTo(' Secrets Hea HeaderMap ', Result);'
replace_value copy 'CopyArray(' Lines Hea HeaderValues ', Lines, 1);'
replace_value chain 'InvoiceReady := CaptionText.Split(Parts).Get(1).' StartsWith EndsW EndsWith "('Gate');"
# IssueDate shares the prefix, but CheckFlag requires a Boolean result.
replace_value newcall 'CheckFlag(' 'InvoiceReady' 'this.IsShipmentR' 'this.IsShipmentReady()'
replace_value retain 'CheckFlag(this.' 'IsDelayed' IsS IsShipmentReady '());'
replace_value trivia 'CheckFlag(this.' 'IsDelayed' IsS IsShipmentReady ' /* existing list */ ());'
replace_value quoted 'CheckFlag(' 'DeliveryAllowed' 'this."Mee' 'this."Meets ""Ready"" Criteria"()'
# Only replace the name. Each accepted call must consume the argument
# already in the file, including comments, without adding another ().
replace_value textarg 'CheckFlag(' Confirm this.IsS this.IsShipmentAddress '(CaptionText));'
replace_value boolarg 'CheckFlag(' not this.IsS this.IsShipmentLate '(this.IsDelayed()));'
replace_value namedarg 'CheckFlag(' Confirm IsShip IsShipmentAddress '(/* destination */ CaptionText));'
replace_value localarg 'CheckFlag(' not IsShip IsShipmentLate '(InvoiceReady));'
    ;;
*) echo "Unsupported argument fixture $OPEN_FILE" >&2; exit 1 ;;
esac
# The compiler accepts an omitted argument list on a parameterless call.
# When available, CodeCop also checks the spelling Zed actually saved.
analyzers=()
if [[ -f "$AL_TOOL_PATH/Microsoft.Dynamics.Nav.CodeCop.dll" ]]; then
    analyzers+=("/analyzer:$AL_TOOL_PATH/Microsoft.Dynamics.Nav.CodeCop.dll")
fi
dotnet "$AL_TOOL_PATH/alc.dll" /project:/tmp/proj /packagecachepath:/tmp/proj/.alpackages \
    "${analyzers[@]}" /out:/tmp/edited.app > /out/artifact-compiled-edits.txt 2>&1 || check=1
cat /out/artifact-compiled-edits.txt
if grep -q 'AA0008' /out/artifact-compiled-edits.txt; then check=1; fi
test -s /tmp/edited.app
exit "$check"
