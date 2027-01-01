reportextension 50101 WidgetReportExt extends WidgetReport
{
    dataset
    {
        add(Detail) { column(Quantity; Qty) { } column(Part; "Part No.") { } }
        addafter(Detail) { dataitem(Peer; Widget) { column(PeerQty; Qty) { } } }
        addlast(Detail) { dataitem(Child; Widget) { column(ChildQty; Qty) { } } }
    }
}
