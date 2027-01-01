pageextension 50101 RemoteExt extends RemoteCard
{
    layout
    {
        movefirst(othergroup; myvalue)
        modify(details) { Visible = false; }
    }
    actions
    {
        moveafter(runnow; runlater)
        modify(runnow) { Visible = false; }
        addlast(operations) { action(Extra) { } }
    }
}
