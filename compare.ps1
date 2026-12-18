# Compares what the engine would enter (emails.entry_proposed) with what people entered in the two sheets.
# Only reads. Writes compare.csv next to this file.
#   .\compare.ps1 -Since 2026-12-02
#   .\compare.ps1 -Since 2026-12-15 -DbContainer postgres -DbUser <user>     (on the server)
param(
    [datetime]$Since = (Get-Date).Date.AddDays(-10),
    [string]$EnquirySheet = '5621905471000452',
    [string]$ItemSheet = '5887687107235716',
    # On the server: the name of the shared postgres container and its user. Empty = the local compose database.
    [string]$DbContainer = '',
    [string]$DbUser = 'postgres'
)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
Set-Location $PSScriptRoot

$envFile = @('.env', '.env.production') | Where-Object { Test-Path $_ } | Select-Object -First 1
$token = ((Get-Content $envFile | Where-Object { $_ -like 'SMARTSHEET_API_TOKEN=*' }) -replace '^SMARTSHEET_API_TOKEN=', '').Trim().Trim('"')
$headers = @{ Authorization = "Bearer $token" }
$api = 'https://api.smartsheet.com/2.0'
$day = $Since.ToString('yyyy-MM-dd')
$sinceUtc = $Since.AddHours(-5.5).ToString('s')   # rows are stamped in UTC, the office is in India

function Squash($text) { ([string]$text -replace '\s+', ' ').Trim() }
# Subjects are compared without "Fwd:", case, spaces and punctuation.
# File names are compared without case, punctuation and extension.
function FileKey($name) { (([string]$name).ToLower() -replace '\.[a-z0-9]{2,5}$', '') -replace '[^a-z0-9]', '' }
function Key($text) { (([string]$text).ToLower() -replace '^(\s*(fwd?|re)\s*:)+', '') -replace '[^a-z0-9]', '' }

# Rows of one sheet made since the date. $want: our name -> start of the column title.
function Read-Sheet($sheet, $want) {
    $columns = (Invoke-RestMethod "$api/sheets/$sheet/columns?includeAll=true" -Headers $headers).data
    $id = @{}
    foreach ($k in $want.Keys) {
        $column = $columns | Where-Object { (Squash $_.title).StartsWith($want[$k]) } | Select-Object -First 1
        if (-not $column) { throw "sheet $sheet has no column starting with '$($want[$k])'" }
        $id[$k] = [string]$column.id
    }
    $page = 0
    do {
        $page++
        $got = Invoke-RestMethod "$api/sheets/$sheet`?pageSize=500&page=$page&columnIds=$($id.Values -join ',')" -Headers $headers
        foreach ($row in $got.rows) {
            $created = $row.createdAt
            if ($created -is [datetime]) { $created = $created.ToUniversalTime().ToString('s') }
            if ([string]$created -lt $sinceUtc) { continue }
            $cells = @{}
            foreach ($c in $row.cells) { $cells[[string]$c.columnId] = if ($null -ne $c.displayValue) { $c.displayValue } else { $c.value } }
            $o = [ordered]@{}
            foreach ($k in $want.Keys) { $o[$k] = $cells[$id[$k]] }
            $o['rowId'] = $row.id
            [pscustomobject]$o
        }
    } while ($page * 500 -lt $got.totalRowCount)
}

$fields = 'party', 'email', 'subject', 'enquiry_date', 'reference_no', 'contact_person', 'contact_no', 'type'
function Same($field, $ours, $theirs) {
    switch ($field) {
        'subject' { return (Key $ours) -eq (Key $theirs) }
        'enquiry_date' { return ([string]$ours + '          ').Substring(0, 10) -eq ([string]$theirs + '          ').Substring(0, 10) }
        'contact_no' {
            # "+91 98300 12345" and "9830012345" are the same number.
            $a = ([string]$ours) -replace '\D', ''; $b = ([string]$theirs) -replace '\D', ''
            if ($a.Length -gt 10) { $a = $a.Substring($a.Length - 10) }
            if ($b.Length -gt 10) { $b = $b.Substring($b.Length - 10) }
            return $a -eq $b
        }
        default { return (Squash $ours) -ieq (Squash $theirs) }
    }
}

$entries = @(Read-Sheet $EnquirySheet ([ordered]@{
    docket = 'Docket No'; enquiry_date = 'Enquiry Date'; party = 'Party Name'; email = 'Enquiry from Email id'
    subject = 'Email Subject Line'; reference_no = 'Reference No'; contact_person = 'Enquiry From Contact Person'
    contact_no = 'Enquiry From Contact No'; type = 'Tender/ Purchase'; holder = 'Account Holder' }) |
    Where-Object docket)   # a row without a docket number is a blank or half-made row
$itemsOf = @{}
foreach ($item in Read-Sheet $ItemSheet ([ordered]@{ docket = 'DOCKET NO.'; qty = 'QTY' })) {
    if (-not $item.docket) { continue }
    # "n", not "count": a hashtable already has a Count of its own.
    if (-not $itemsOf[$item.docket]) { $itemsOf[$item.docket] = @{ n = 0; qty = 0.0 } }
    $itemsOf[$item.docket].n++
    $itemsOf[$item.docket].qty += [double]("0" + ([string]$item.qty -replace '[^\d.]', ''))
}

$sql = "select coalesce(json_agg(t), '[]') from (select id, sender, subject, to_char(sent_at at time zone 'Asia/Kolkata', 'YYYY-MM-DD HH24:MI') as sent, status, category, entry_proposed as p from emails where sent_at >= '$day' and status <> 'saved' order by sent_at, id) t"
$json = if ($DbContainer) { docker exec -i $DbContainer psql -U $DbUser -d email_engine -At -c $sql | Out-String }
    else { docker compose exec -T db psql -U postgres -d email_engine -At -c $sql | Out-String }
if ($LASTEXITCODE -ne 0) { throw 'could not read the database (is Docker running?)' }
$mails = ConvertFrom-Json $json
$mails = @($mails | ForEach-Object { $_ })

function New-Row($result, $mail, $entry) {
    $row = [ordered]@{
        result = $result; mail_id = $mail.id; sender = $mail.sender; sent = $mail.sent; mail_subject = $mail.subject
        category = $mail.category; docket = $entry.docket; account_holder = $entry.holder
    }
    foreach ($f in $fields) {
        $ours = $mail.p.enquiry.$f; $theirs = $entry.$f
        $row["our_$f"] = $ours; $row["sheet_$f"] = $theirs
        $row["same_$f"] = if ($mail.p -and $entry) { Same $f $ours $theirs } else { $null }
    }
    $row.our_items = if ($mail.p) { @($mail.p.items).Count } else { $null }
    $row.sheet_items = if ($entry) { [int]$itemsOf[$entry.docket].n } else { $null }
    $ourQty = 0.0; foreach ($i in @($mail.p.items)) { if ($i.qty) { $ourQty += [double]$i.qty } }
    $row.our_qty = if ($mail.p) { [math]::Round($ourQty, 3) } else { $null }
    $row.sheet_qty = if ($entry) { [math]::Round([double]$itemsOf[$entry.docket].qty, 3) } else { $null }
    $row.problems = @($mail.p.problems) -join '; '
    # The files: what we would attach against what is on the staff's row (one read per matched row).
    $ourFiles = if ($mail.p.files) { @($mail.p.files) } else { @() }
    $sheetFiles = @()
    if ($mail.p -and $entry) { $sheetFiles = @((Invoke-RestMethod "$api/sheets/$EnquirySheet/rows/$($entry.rowId)/attachments?pageSize=100" -Headers $headers).data | ForEach-Object { $_.name }) }
    $ourKeys = @($ourFiles | ForEach-Object { FileKey $_ }); $sheetKeys = @($sheetFiles | ForEach-Object { FileKey $_ })
    $row.our_files = $ourFiles -join '; '
    $row.sheet_files = $sheetFiles -join '; '
    $row.files_missing_on_sheet = @($ourFiles | Where-Object { $sheetKeys -notcontains (FileKey $_) }) -join '; '
    $row.files_only_on_sheet = @($sheetFiles | Where-Object { $ourKeys -notcontains (FileKey $_) }) -join '; '
    [pscustomobject]$row
}

$used = @{}
$report = @(foreach ($mail in $mails) {
    $p = $mail.p
    $entry = $null
    if ($p.enquiry.reference_no) { $entry = $entries | Where-Object { (Squash $_.reference_no) -ieq $p.enquiry.reference_no } | Select-Object -First 1 }
    if (-not $entry) {
        $key = if ($p) { Key $p.enquiry.subject } else { Key $mail.subject }
        $found = @($entries | Where-Object { $key -and (Key $_.subject) -eq $key })
        $sameEmail = @($found | Where-Object { $p -and (Squash $_.email) -ieq $p.enquiry.email })
        $entry = if ($sameEmail) { $sameEmail[0] } elseif ($found) { $found[0] } else { $null }
    }
    if (-not $entry -and $p -and $p.enquiry.email -ne 'NA') {
        # People sometimes shorten the subject: the same customer address on the same enquiry date is the same enquiry.
        $entry = $entries | Where-Object { (Squash $_.email) -ieq $p.enquiry.email -and (Same 'enquiry_date' $_.enquiry_date $p.enquiry.enquiry_date) } | Select-Object -First 1
    }
    if ($entry) { $used[$entry.docket] = $true }
    $result = if ($p -and $entry) { 'both' } elseif ($p) { 'ours only: no entry in the sheet' }
        elseif ($entry) { 'sheet only: our code made no row' } else { 'neither (not an enquiry)' }
    New-Row $result $mail $entry
})
$report += @($entries | Where-Object { -not $used[$_.docket] } | ForEach-Object { New-Row 'entry without mail' $null $_ })
$report | Export-Csv compare.csv -NoTypeInformation -Encoding UTF8

"Since $day : $($mails.Count) mail(s) saved, $(@($mails | Where-Object { $_.p }).Count) with a proposed row, $($entries.Count) entries in the sheet."
$report | Group-Object result | Sort-Object Name | ForEach-Object { '  {0,-36} {1}' -f $_.Name, $_.Count }
$both = @($report | Where-Object { $_.result -eq 'both' })
if ($both) {
    "Of the $($both.Count) that are in both, the same value in:"
    foreach ($f in $fields) { '  {0,-16} {1}' -f $f, @($both | Where-Object { $_."same_$f" }).Count }
    $withItems = @($both | Where-Object { $_.sheet_items -gt 0 })
    "Of the $($withItems.Count) whose entry has items in the item sheet:"
    '  same item count  {0}' -f @($withItems | Where-Object { $_.our_items -eq $_.sheet_items }).Count
    '  same total KMS   {0}' -f @($withItems | Where-Object { [math]::Abs($_.our_qty - $_.sheet_qty) -lt 0.01 }).Count
    $listed = @($both | Where-Object { $_.our_files })
    "Files, of the $($listed.Count) in both for which we list files:"
    '  staff row carries a Gmail print        {0}' -f @($listed | Where-Object { $_.sheet_files -like '*Gmail - *' }).Count
    '  our print name is on the staff row     {0}' -f @($listed | Where-Object { $_.files_missing_on_sheet -notlike '*Gmail - *' }).Count
    $attached = @($listed | Where-Object { $_.our_files -like '*; *' })
    '  mails with attachments                 {0}' -f $attached.Count
    '  every file of ours is on the staff row {0}' -f @($attached | Where-Object { -not $_.files_missing_on_sheet }).Count
}
'Entries without mail, by type and account holder:'
$report | Where-Object { $_.result -eq 'entry without mail' } | Group-Object sheet_type, account_holder | Sort-Object Count -Descending |
    ForEach-Object { '  {0,-40} {1}' -f $_.Name, $_.Count }
"Every row is in $PSScriptRoot\compare.csv"
