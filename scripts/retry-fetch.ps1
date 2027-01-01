#Requires -Version 5.1
<#
    Run a package or tool download command on PowerShell and retry only on
    transient network, mirror, or HTTP 429/5xx fetch failures. Real packaging,
    compilation, and local failures exit immediately on the first attempt.

    Usage, from inside PowerShell (a workflow step with `shell: pwsh`):
        ./scripts/retry-fetch.ps1 [-Attempts N] [-Delays CSV] [-VerifyCommand NAME] -- <command> [args...]
        ./scripts/retry-fetch.ps1 -VerifyCommand ffmpeg -- choco install ffmpeg -y --no-progress
        ./scripts/retry-fetch.ps1 -ScriptBlock { Install-Module -Name PSScriptAnalyzer -RequiredVersion 1.25.0 -Scope CurrentUser -Force -ErrorAction Stop }

    Always put `--` before a native command: without it, an argument such as `-c` binds to this
    script's own parameters (PowerShell matches parameter prefixes). `pwsh -File` passes `--` on
    as text instead of ending the parameters, so call the script from a PowerShell session.

    An attempt fails when it throws, when it leaves a non-zero $LASTEXITCODE (a native program,
    a .ps1 script, or a function or -ScriptBlock that runs one; aliases are followed), or when
    any error record other than a native program's stderr line reaches the output, even if
    nothing threw. Error records are kept with their inner exceptions' messages.
    Warnings are kept with the output, so a package source that could not be reached counts.

    Defaults: 4 attempts in all (the first try and up to 3 retries), pausing 10, 30 and 60 s.
    -VerifyCommand also fails an attempt that exits 0 but leaves the named command missing from
    PATH (Chocolatey can report success after a download error), and retries it when the output
    shows a fetch error.
#>
[CmdletBinding(DefaultParameterSetName = 'Command')]
param(
    [ValidateRange(1, 20)]
    [int] $Attempts = 4,

    [string] $Delays = '10,30,60',

    [string] $VerifyCommand = '',

    [Parameter(ParameterSetName = 'ScriptBlock', Mandatory = $true)]
    [scriptblock] $ScriptBlock,

    [Parameter(ParameterSetName = 'Command', Position = 0, Mandatory = $true)]
    [string] $Command,

    [Parameter(ParameterSetName = 'Command', Position = 1, ValueFromRemainingArguments = $true)]
    [string[]] $Arguments = @()
)

$ErrorActionPreference = 'Stop'

function Resolve-DelayList {
    param([Parameter(Mandatory = $true)][string] $Csv)

    if ([string]::IsNullOrWhiteSpace($Csv)) {
        throw 'retry-fetch: -Delays must not be empty.'
    }

    $parts = $Csv.Split(',')
    $values = New-Object -TypeName 'System.Collections.Generic.List[int]'
    foreach ($part in $parts) {
        $trimmed = $part.Trim()
        $parsed = 0
        if ([string]::IsNullOrEmpty($trimmed) -or -not [int]::TryParse($trimmed, [ref] $parsed) -or $parsed -lt 0) {
            throw "retry-fetch: delay must be a non-negative integer in seconds (got '$part')."
        }
        $values.Add($parsed)
    }
    return $values.ToArray()
}

<#
    The output is matched case-insensitively, in four classes checked in this order:

    1. A failure that is not about the network (compiler, lockfile, dpkg, unknown command):
       never retried, whatever else the output says.
    2. A network, DNS, TLS, package-source or server-side (429, 5xx) error: retried, even when
       the output also holds a refusal, since one may cause the other (PowerShellGet prints
       "No match was found" when it could not reach the gallery at all).
    3. A refusal from a server that answered (401, 403, 404, no such package): not retried.
    4. A download that failed without a reason from 2 or 3: retried.
#>
function Test-OutputMatch {
    param(
        [Parameter(Mandatory = $true)][string] $Output,
        [Parameter(Mandatory = $true)][string[]] $Pattern
    )

    foreach ($item in $Pattern) {
        if ($Output -imatch "(?m)$item") {
            return $true
        }
    }
    return $false
}

$HardFailurePatterns = @(
    'error: could not compile',
    '^error\[E\d+\]:',
    'npm (err!|error) code EUSAGE',
    'can only install packages when your package\.json and package-lock\.json',
    'dpkg-deb: error:',
    'dpkg: error processing',
    'conflicting dependencies',
    'capability name .* was not recognized',
    'is not recognized as (a|the) name of a cmdlet',
    'unknown (target|toolchain|command|option)'
)

$TransientFailurePatterns = @(
    'unable to resolve package source',
    'spurious network error',
    'temporary failure resolving',
    'temporary failure in name resolution',
    'could not resolve',
    'name or service not known',
    'the remote name could not be resolved',
    'no such host',
    'dns error',
    'could not connect',
    'unable to connect',
    'timed out',
    'connection reset',
    'connection refused',
    'connection failed',
    'connection closed',
    'connection was forcibly closed',
    'underlying connection was closed',
    'unable to read data from the transport connection',
    'unexpected eof',
    'premature close',
    'socket hang up',
    'empty reply from server',
    '(send failure|connection|socket)[^.\n]*broken pipe',
    'network is unreachable',
    'no route to host',
    'ETIMEDOUT|ECONNRESET|ECONNREFUSED|EAI_AGAIN|ENOTFOUND|ESOCKETTIMEDOUT|ERR_SOCKET_TIMEOUT|EHOSTUNREACH|ENETUNREACH',
    'sockettimeoutexception|connectexception|unknownhostexception|sslhandshakeexception|sslexception',
    '(^|[^a-z0-9])(ssl|tls)[^a-z0-9][^\n]*(reset|eof|timeout|connect|handshake|wrong version|unexpected)',
    'gnutls_handshake\(\) failed',
    'gnutls (recv|send) error',
    '(http(/[0-9.]+)?|status( code)?|got|returned( an)?( error)?|response code|server returned( an)?( error)?):?\s*\(?(429|500|502|503|504)([^0-9]|$)',
    '(^|[^0-9])(429|500|502|503|504)\)?\s*\(?(too many requests|internal server error|bad gateway|service unavailable|server unavailable|gateway timeout)',
    '(too many requests|internal server error|bad gateway|service unavailable|server unavailable|gateway timeout)',
    'curl: \((6|7|18|28|35|52|55|56|92)\)',
    '0x800f0954|0x80072ee2|0x80072ee7|0x80072efd|0x80072efe|0x80072f78|0x802440',
    # .NET itself can fail with this while PowerShell writes down an error, about once in 4000
    # starts on a fresh Windows machine. It takes the place of the error, which is lost.
    'object synchronization method was called from an unsynchronized block of code'
)

$PermanentRefusalPatterns = @(
    'the package was not found',
    'no match was found for the specified search criteria',
    'failed to find package',
    '(http(/[0-9.]+)?|status( code)?|got|returned( an)?( error)?|response code|server returned( an)?( error)?):?\s*\(?(401|403|404)([^0-9]|$)',
    '(^|[^0-9])(401|403|404)\)?\s+\(?(unauthorized|forbidden|not found)'
)

$FailedDownloadPatterns = @(
    'failed to fetch',
    'failed to download',
    'download failed',
    'error downloading',
    'download of .* failed',
    'could not download',
    'error sending request',
    'fetch failed'
)

function Test-RetryableFetchError {
    param([Parameter(Mandatory = $true)][AllowEmptyString()][string] $Output)

    if ([string]::IsNullOrWhiteSpace($Output)) {
        return $false
    }
    if (Test-OutputMatch -Output $Output -Pattern $HardFailurePatterns) {
        return $false
    }
    if (Test-OutputMatch -Output $Output -Pattern $TransientFailurePatterns) {
        return $true
    }
    if (Test-OutputMatch -Output $Output -Pattern $PermanentRefusalPatterns) {
        return $false
    }
    return (Test-OutputMatch -Output $Output -Pattern $FailedDownloadPatterns)
}

function Test-CommandPresent {
    param([Parameter(Mandatory = $true)][string] $Name)

    if ($null -ne (Get-Command -Name $Name -ErrorAction SilentlyContinue)) {
        return $true
    }

    # On Windows, installers such as Chocolatey update Machine/User PATH in the registry;
    # merge any newly added entries into the current process PATH before checking again.
    if ($env:OS -eq 'Windows_NT') {
        $currentEntries = @($env:PATH -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
        $seen = New-Object -TypeName 'System.Collections.Generic.HashSet[string]' -ArgumentList @([System.StringComparer]::OrdinalIgnoreCase)
        $merged = New-Object -TypeName 'System.Collections.Generic.List[string]'
        foreach ($entry in $currentEntries) {
            if ($seen.Add($entry)) {
                $merged.Add($entry)
            }
        }
        foreach ($scope in @('Machine', 'User')) {
            $scopePath = [Environment]::GetEnvironmentVariable('Path', $scope)
            if (-not [string]::IsNullOrWhiteSpace($scopePath)) {
                foreach ($entry in ($scopePath -split ';')) {
                    if (-not [string]::IsNullOrWhiteSpace($entry) -and $seen.Add($entry)) {
                        $merged.Add($entry)
                    }
                }
            }
        }
        $env:PATH = $merged -join ';'
        if ($null -ne (Get-Command -Name $Name -ErrorAction SilentlyContinue)) {
            return $true
        }
    }

    return $false
}

function Format-ExceptionText {
    param([Parameter(Mandatory = $true)][System.Management.Automation.ErrorRecord] $ErrorRecord)

    $parts = New-Object -TypeName 'System.Collections.Generic.List[string]'
    if ($null -ne $ErrorRecord.ErrorDetails -and -not [string]::IsNullOrWhiteSpace($ErrorRecord.ErrorDetails.Message)) {
        $parts.Add([string] $ErrorRecord.ErrorDetails.Message)
    }
    $ex = $ErrorRecord.Exception
    while ($null -ne $ex) {
        if (-not [string]::IsNullOrWhiteSpace($ex.Message)) {
            $parts.Add([string] $ex.Message)
        }
        $ex = $ex.InnerException
    }
    if ($parts.Count -eq 0) {
        $parts.Add([string] $ErrorRecord)
    }
    return ($parts -join "`n")
}

$delayValues = @(Resolve-DelayList -Csv $Delays)

if ($PSCmdlet.ParameterSetName -eq 'Command' -and $Command -eq '--') {
    if ($Arguments.Count -lt 1) {
        throw 'retry-fetch: missing command after --.'
    }
    $Command = $Arguments[0]
    if ($Arguments.Count -gt 1) {
        $Arguments = @($Arguments[1..($Arguments.Count - 1)])
    } else {
        $Arguments = @()
    }
}

<#
    Prints one record from the command's merged output, error and warning streams where it
    belongs, keeps its text for classification, and returns $true when the record is an error
    that is not a native command's stderr line. Such an error means the attempt failed even if
    nothing threw: a script-module function (Install-Module, or Add-WindowsCapability through
    the Windows PowerShell compatibility proxy) reports failure with a non-terminating
    Write-Error, which the caller's $ErrorActionPreference does not reach.
#>
function Receive-OutputRecord {
    # Not mandatory on purpose: a mandatory parameter refuses an empty string, and a blank output
    # line is an empty string (and an empty one inside $Lines once it has been kept).
    param(
        $Record,
        [System.Collections.Generic.List[string]] $Lines
    )

    if ($Record -is [System.Management.Automation.ErrorRecord]) {
        $isNativeStderr = ([string] $Record.FullyQualifiedErrorId).StartsWith('NativeCommandError')
        # Keep the inner exceptions' messages too: the reason ("The remote name could not be
        # resolved") is often only there.
        $text = if ($isNativeStderr) { $Record.ToString() } else { Format-ExceptionText -ErrorRecord $Record }
        $Lines.Add($text)
        [Console]::Error.WriteLine($text)
        return (-not $isNativeStderr)
    }
    if ($Record -is [System.Management.Automation.WarningRecord]) {
        $Lines.Add('WARNING: ' + $Record.Message)
        Write-Warning -Message $Record.Message
        return $false
    }
    $text = [string] $Record
    $Lines.Add($text)
    [Console]::Out.WriteLine($text)
    return $false
}

# A native program runs with $ErrorActionPreference 'Continue', so its stderr cannot stop it;
# anything else runs with 'Stop'. Aliases are followed to what they name. Whatever the command
# is, a non-zero $LASTEXITCODE fails the attempt: it is reset before every attempt, and a
# native program, a .ps1 script (npm resolves to npm.ps1 on Windows) or a function that runs
# one sets it.
$isNativeApp = $false
if ($PSCmdlet.ParameterSetName -eq 'Command') {
    $commandInfo = Get-Command -Name $Command -ErrorAction Stop
    while ($commandInfo.CommandType -eq [System.Management.Automation.CommandTypes]::Alias -and $null -ne $commandInfo.ResolvedCommand) {
        $commandInfo = $commandInfo.ResolvedCommand
    }
    $isNativeApp = $commandInfo.CommandType -eq [System.Management.Automation.CommandTypes]::Application
}

for ($attempt = 1; $attempt -le $Attempts; $attempt++) {
    $lines = New-Object -TypeName 'System.Collections.Generic.List[string]'
    $rc = 0
    # One flag per output record, $true for an error record that is not native stderr.
    $errorFlags = @()
    $prevEap = $ErrorActionPreference
    # A script that ends without `exit`, or a script block of cmdlets, leaves $LASTEXITCODE as it
    # was; start every attempt from 0 so an older value is never taken for this attempt's.
    Set-Variable -Name LASTEXITCODE -Value 0 -Scope Global

    try {
        if ($PSCmdlet.ParameterSetName -eq 'ScriptBlock') {
            $ErrorActionPreference = 'Stop'
            $errorFlags = @(& $ScriptBlock 2>&1 3>&1 | ForEach-Object { Receive-OutputRecord -Record $_ -Lines $lines })
        } else {
            $ErrorActionPreference = if ($isNativeApp) { 'Continue' } else { 'Stop' }
            $errorFlags = @(& $Command @Arguments 2>&1 3>&1 | ForEach-Object { Receive-OutputRecord -Record $_ -Lines $lines })
        }
        if ($LASTEXITCODE -ne 0) {
            $rc = [int] $LASTEXITCODE
        }
    } catch {
        $errText = Format-ExceptionText -ErrorRecord $_
        $lines.Add($errText)
        [Console]::Error.WriteLine($errText)
        $rc = 1
        # With $PSNativeCommandUseErrorActionPreference a native failure throws; keep its code.
        $exitCodeProperty = $_.Exception.PSObject.Properties['ExitCode']
        if ($null -ne $exitCodeProperty -and [int] $exitCodeProperty.Value -ne 0) {
            $rc = [int] $exitCodeProperty.Value
        }
    } finally {
        $ErrorActionPreference = $prevEap
    }

    if ($rc -eq 0 -and $errorFlags -contains $true) {
        [Console]::Error.WriteLine("retry-fetch: the command reported an error on attempt $attempt/$Attempts; counting the attempt as failed.")
        $rc = 1
    }

    if ($rc -eq 0 -and -not [string]::IsNullOrWhiteSpace($VerifyCommand)) {
        if (-not (Test-CommandPresent -Name $VerifyCommand)) {
            [Console]::Error.WriteLine("retry-fetch: expected command '$VerifyCommand' was not found on PATH after attempt $attempt/$Attempts.")
            $rc = 1
        }
    }

    if ($rc -eq 0) {
        exit 0
    }

    $combinedOutput = $lines -join "`n"
    if (-not (Test-RetryableFetchError -Output $combinedOutput)) {
        [Console]::Error.WriteLine("retry-fetch: failure on attempt $attempt/$Attempts is not a transient fetch error; not retrying.")
        exit $rc
    }

    if ($attempt -ge $Attempts) {
        [Console]::Error.WriteLine("retry-fetch: attempt $attempt/$Attempts failed with transient fetch error; giving up.")
        exit $rc
    }

    $delayIdx = $attempt - 1
    if ($delayIdx -ge $delayValues.Count) {
        $delayIdx = $delayValues.Count - 1
    }
    $delay = $delayValues[$delayIdx]
    [Console]::Error.WriteLine("retry-fetch: attempt $attempt/$Attempts failed with transient fetch error; retrying in ${delay}s...")
    if ($delay -gt 0) {
        Start-Sleep -Seconds $delay
    }
}
