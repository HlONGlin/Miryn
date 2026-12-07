param(
    [ValidateSet("Desktop", "Host")]
    [string]$Mode = "Desktop",
    [string]$BinaryPath = "",
    [string]$TaskName = "MirynAutoStart",
    [string]$ServerUrl = "",
    [string]$ApiToken = "",
    [string]$AccessKey = "",
    [switch]$Uninstall
)

$ErrorActionPreference = "Stop"

# Registers a Windows Scheduled Task for reliable background auto-start without
# requiring a Windows SCM dispatcher (avoids Error 1053 on standard executables).
# -Mode Desktop : starts Miryn-portable.exe at user logon (interactive desktop + tray)
# -Mode Host    : starts miryn-host.exe at system startup under SYSTEM (requires Administrator)

if ($Uninstall) {
    Write-Host "[Miryn] Removing scheduled task '$TaskName'..."
    Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false -ErrorAction SilentlyContinue
    # Clean up legacy SCM service entry if previously created.
    if (Get-Service -Name "MirynService" -ErrorAction SilentlyContinue) {
        sc.exe stop MirynService 2>$null | Out-Null
        sc.exe delete MirynService 2>$null | Out-Null
    }
    Write-Host "[Miryn] Auto-start task '$TaskName' removed."
    exit 0
}

$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..\..")
if ([string]::IsNullOrWhiteSpace($BinaryPath)) {
    if ($Mode -eq "Host") {
        $BinaryPath = Join-Path $RepoRoot "target\release\miryn-host.exe"
    } else {
        $BinaryPath = Join-Path $RepoRoot "dist\windows\Miryn-portable.exe"
    }
}

if (!(Test-Path $BinaryPath)) {
    throw "Miryn executable not found at: $BinaryPath"
}

$ResolvedBin = (Resolve-Path $BinaryPath).Path
$WorkDir = Split-Path -Parent $ResolvedBin
$Action = New-ScheduledTaskAction -Execute $ResolvedBin -WorkingDirectory $WorkDir
$Settings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries `
    -ExecutionTimeLimit ([TimeSpan]::Zero) `
    -RestartCount 3 `
    -RestartInterval (New-TimeSpan -Minutes 1)

if ($Mode -eq "Host") {
    $IsAdmin = ([Security.Principal.WindowsPrincipal] [Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator
    )
    if (-not $IsAdmin) {
        throw "Host startup mode requires an elevated Administrator PowerShell prompt."
    }
    if ($ServerUrl -or $ApiToken -or $AccessKey) {
        if ($ApiToken -match '[\r\n]' -or $AccessKey -match '[\r\n]') {
            throw "Miryn credentials must be single-line values."
        }
        $ParsedUrl = $null
        if ($ServerUrl -and (![uri]::TryCreate($ServerUrl, [UriKind]::Absolute, [ref]$ParsedUrl) -or
            $ParsedUrl.Scheme -notin @("http", "https") -or $ParsedUrl.UserInfo)) {
            throw "Miryn node URL must be an HTTP or HTTPS address."
        }

        $ConfigDir = Join-Path $env:ProgramData "Miryn"
        New-Item -ItemType Directory -Path $ConfigDir -Force | Out-Null
        $ConfigAcl = New-Object System.Security.AccessControl.DirectorySecurity
        $ConfigAcl.SetAccessRuleProtection($true, $false)
        foreach ($Sid in @("S-1-5-18", "S-1-5-32-544")) {
            $Identity = New-Object System.Security.Principal.SecurityIdentifier($Sid)
            $Rule = New-Object System.Security.AccessControl.FileSystemAccessRule(
                $Identity, "FullControl", "ContainerInherit,ObjectInherit", "None", "Allow"
            )
            $ConfigAcl.AddAccessRule($Rule)
        }
        Set-Acl -LiteralPath $ConfigDir -AclObject $ConfigAcl
        @{
            executable = $ResolvedBin
            server = $ServerUrl
            token = $ApiToken
            key = $AccessKey
        } | ConvertTo-Json -Compress | Set-Content -LiteralPath (Join-Path $ConfigDir "host.json") -Encoding UTF8
        $Runner = Join-Path $ConfigDir "start-host.ps1"
        @(
            '$config = Get-Content -LiteralPath (Join-Path $PSScriptRoot "host.json") -Raw | ConvertFrom-Json'
            '$env:MIRYN_SERVER_URL = $config.server'
            '$env:MIRYN_API_TOKEN = $config.token'
            '$env:MIRYN_ACCESS_KEY = $config.key'
            '$env:MIRYN_DATA_DIR = $PSScriptRoot'
            '& $config.executable'
            'exit $LASTEXITCODE'
        ) | Set-Content -LiteralPath $Runner -Encoding UTF8
        $Action = New-ScheduledTaskAction -Execute "powershell.exe" -Argument ('-NoProfile -File "' + $Runner + '"') -WorkingDirectory $ConfigDir
    }
    $Trigger = New-ScheduledTaskTrigger -AtStartup
    $Principal = New-ScheduledTaskPrincipal -UserId "NT AUTHORITY\SYSTEM" -LogonType ServiceAccount -RunLevel Highest
} else {
    $Trigger = New-ScheduledTaskTrigger -AtLogOn
    $Principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME -LogonType Interactive -RunLevel Limited
}

Register-ScheduledTask `
    -TaskName $TaskName `
    -Action $Action `
    -Trigger $Trigger `
    -Settings $Settings `
    -Principal $Principal `
    -Description "Miryn unattended remote access auto-start ($Mode mode)." `
    -Force | Out-Null

Write-Host "[Miryn] Scheduled task '$TaskName' ($Mode) registered for: $ResolvedBin"
Write-Host "[Miryn] Start now with: Start-ScheduledTask -TaskName '$TaskName'"
