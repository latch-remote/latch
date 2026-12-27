# Exercise the installer's task and listener logic without touching Windows
# tasks, real processes, the registry or an installed copy of Latch.
$ErrorActionPreference = 'Stop'
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile(
    (Join-Path $PSScriptRoot 'install-host.ps1'), [ref]$null, [ref]$errors)
if ($errors.Count) { throw ($errors | Out-String) }
foreach ($name in 'Invoke-LatchInstall', 'Test-InstalledHostListening') {
    $fn = $ast.Find({ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name }, $false)
    if (!$fn) { throw "Missing $name" }
    . ([scriptblock]::Create($fn.Extent.Text))
}

$Me = 'S-1-5-21-1-2-3-1001'
$DestDir = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
$DestExe = Join-Path $DestDir 'latch-host.exe'
$marker = Join-Path $DestDir 'stopped-logon'
function Get-ScheduledTask {
    [pscustomobject]@{ TaskName = 'LatchHostLogon-another-user'; TaskPath = '\'; State = 'Running' }
    [pscustomobject]@{ TaskName = "LatchHostLogon-$Me"; TaskPath = '\Other\'; State = 'Running' }
    if ($state) { [pscustomobject]@{ TaskName = "LatchHostLogon-$Me"; TaskPath = '\'; State = $state } }
}
function Record-TaskAction($action) {
    if ($TaskName -ne "LatchHostLogon-$Me" -or $TaskPath -ne '\') { throw "Unexpected task $TaskPath$TaskName" }
    $events.Add($action)
}
function Disable-ScheduledTask($TaskName, $TaskPath) { Record-TaskAction 'disable' }
function Stop-ScheduledTask($TaskName, $TaskPath) { Record-TaskAction 'stop' }
function Enable-ScheduledTask($TaskName, $TaskPath) { Record-TaskAction 'enable' }
function Start-Sleep {}
function Invoke-RestMethod($Headers) {
    if ($Headers['x-latch-local-control'] -ne 'fixture') { throw 'Missing test token' }
    $events.Add('quit')
    if (!$running) { throw 'No listener' }
    Set-Content -LiteralPath $marker -Value 'installer'
}
function Get-NetTCPConnection { [pscustomobject]@{ LocalAddress = $address; OwningProcess = 135 } }
function Get-Process($Id) { if ($Id -eq 135) { [pscustomobject]@{ Path = $ownerPath } } }

function Test-Install($state, $running, $fail, $expected) {
    $events = [Collections.Generic.List[string]]::new()
    Set-Content -LiteralPath $marker -Value 'owner'
    try {
        Invoke-LatchInstall {
            $events.Add('copy')
            if ($fail) { throw 'copy failed' }
        }
        if ($fail) { throw 'Installer swallowed a copy failure' }
    } catch {
        if (!$fail -or $_.Exception.Message -ne 'copy failed') { throw }
    }
    if (($events -join ',') -ne $expected) { throw "Expected $expected, got $events" }
    if ($running) {
        if (Test-Path -LiteralPath $marker) { throw 'Installer left its Stop marker behind' }
    } elseif ((Get-Content -LiteralPath $marker) -ne 'owner') { throw 'Installer erased an intentional Stop' }
}

New-Item -ItemType Directory -Path $DestDir | Out-Null
try {
    Set-Content -LiteralPath (Join-Path $DestDir 'local-control-token') -Value 'fixture'
    Test-Install 'Running' $true $true 'disable,quit,stop,copy,enable'
    Test-Install 'Ready' $true $false 'disable,quit,copy,enable'
    Test-Install 'Ready' $false $true 'disable,quit,copy,enable'
    Test-Install 'Disabled' $false $true 'quit,copy'
    Test-Install $null $false $false 'quit,copy'
    $address = '127.0.0.1'
    $ownerPath = 'other.exe'
    if (Test-InstalledHostListening) { throw 'Accepted another executable' }
    $ownerPath = $DestExe
    if (!(Test-InstalledHostListening)) { throw 'Missed installed listener' }
    $address = '192.0.2.1'
    if (Test-InstalledHostListening) { throw 'Accepted a non-loopback-only listener' }
    Write-Output 'Installer watchdog and listener checks passed.'
} finally {
    Remove-Item -LiteralPath $DestDir -Recurse -Force
}
