# Signs a mailbox in with Google and saves its sign-in token in .env. For a mailbox that has `token_env` in
# config.toml: one without 2-Step Verification, where an app password cannot exist (README section 1).
# Run it on a PC with a browser, in the project folder:
#   .\mail-login.ps1 puja.agarwal@laserpowerinfra.com LASER_PUJA_TOKEN
# The browser shows Google's own sign-in page. The password is typed there and never reaches this script.
# Run it again when the engine logs "the sign-in is no longer valid" (the password was changed, or the access removed).
param(
    [Parameter(Mandatory)][string]$Address,
    # Name of the .env line the token is saved in: the mailbox's `token_env` in config.toml.
    [Parameter(Mandatory)][ValidatePattern('^[A-Za-z_][A-Za-z0-9_]*$')][string]$EnvName
)
$ErrorActionPreference = 'Stop'
$envFile = Join-Path $PSScriptRoot '.env'

function Read-EnvValue($name) {
    (([IO.File]::ReadAllLines($envFile) | Where-Object { $_ -like "$name=*" }) -replace "^$name=", '' | Select-Object -Last 1) -replace '^\s*["'']?|["'']?\s*$', ''
}

# The same Google client as the Drive login.
$clientId = Read-EnvValue 'GOOGLE_CLIENT_ID'
$clientSecret = Read-EnvValue 'GOOGLE_CLIENT_SECRET'
if (-not $clientId -or -not $clientSecret) { throw '.env needs GOOGLE_CLIENT_ID and GOOGLE_CLIENT_SECRET (the same two lines as for Drive).' }

# Google sends the browser back to this PC with a one-time code. A "Desktop app" client may use any localhost port.
$redirect = 'http://localhost:53682/'
$state = [guid]::NewGuid().ToString('N')
# Mail access, and the address of who signed in (to refuse a sign-in with the wrong account).
$scope = 'https://mail.google.com/ https://www.googleapis.com/auth/userinfo.email'
$ask = [ordered]@{ client_id = $clientId; redirect_uri = $redirect; response_type = 'code'; scope = $scope; access_type = 'offline'; prompt = 'consent'; login_hint = $Address; state = $state }
$url = 'https://accounts.google.com/o/oauth2/v2/auth?' + (($ask.GetEnumerator() | ForEach-Object { "$($_.Key)=$([uri]::EscapeDataString($_.Value))" }) -join '&')

$listener = [System.Net.HttpListener]::new()
$listener.Prefixes.Add($redirect)
$listener.Start()
try {
    Write-Host "Sign in as $Address in the browser that opens now, and click Allow."
    Write-Host "If no browser opens, paste this link into a browser on this PC:`n$url`n"
    Start-Process $url
    do {
        $waiting = $listener.GetContextAsync()
        while (-not $waiting.Wait(500)) { }   # in short waits, so Ctrl+C stops the script
        $context = $waiting.Result
        $back = $context.Request.QueryString
        $done = $back['code'] -or $back['error']   # a browser also asks for /favicon.ico: that one is not the answer
        $page = [Text.Encoding]::UTF8.GetBytes($(if ($done) { '<h2>Google has answered. Go back to the PowerShell window for the result.</h2>' } else { '' }))
        $context.Response.ContentType = 'text/html; charset=utf-8'
        $context.Response.Close($page, $true)   # waits until the browser has the page
    } until ($done)
}
finally { $listener.Stop() }

if ($back['error']) { throw "Google did not give access: $($back['error']). Nothing saved." }
if ($back['state'] -ne $state) { throw 'The answer does not belong to this sign-in. Nothing saved. Run the script again.' }

$form = @{ code = $back['code']; client_id = $clientId; client_secret = $clientSecret; redirect_uri = $redirect; grant_type = 'authorization_code' }
$got = Invoke-RestMethod -Method Post -Uri 'https://oauth2.googleapis.com/token' -Body $form
if (-not $got.refresh_token) { throw 'Google gave no sign-in token. Nothing saved. Run the script again.' }
# On Google's page the mail access is a box the person can leave unticked.
if (" $($got.scope) " -notlike '* https://mail.google.com/ *') { throw 'The mail access was not ticked on Google''s page. Nothing saved. Run the script again and tick it.' }
$who = (Invoke-RestMethod -Uri "https://oauth2.googleapis.com/tokeninfo?access_token=$([uri]::EscapeDataString($got.access_token))").email
if ($who -ne $Address) { throw "Signed in as $who, not as $Address. Nothing saved. Run the script again and choose $Address." }

# The line replaces an earlier one of the same name. Written without a byte-order mark: with one, Docker and the
# engine would not know the file's first line.
$lines = @([IO.File]::ReadAllLines($envFile) | Where-Object { $_ -notlike "$EnvName=*" }) + "$EnvName=$($got.refresh_token)"
[IO.File]::WriteAllLines($envFile, $lines)

Write-Host "Done: the sign-in of $who is saved in .env as $EnvName."
Write-Host "Next:"
Write-Host "  1. config.toml, block of $Address`: token_env = `"$EnvName`" in place of its password_env line."
Write-Host "  2. Test it: the --check command of README section 3."
Write-Host "  3. On the server: the same $EnvName line in .env.production and the same change in config.toml, then"
Write-Host "     docker compose up -d --force-recreate email-auto-engine"
