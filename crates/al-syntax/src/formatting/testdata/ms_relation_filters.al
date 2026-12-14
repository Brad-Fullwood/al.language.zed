table 50100 Probe
{
    fields
    {
        field(1; Choice; Boolean) { }
        field(2; LinkCode; Code[20])
        {
            TableRelation = if (Choice = const(true)) Customer."No."
                                where("No." = filter('A*'))
            else
            Vendor."No."
                where("No." = filter('B*'));
            Caption = 'Link';
        }
    }
}
