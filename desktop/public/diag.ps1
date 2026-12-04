# Rove diagnostics (Windows). Run it in PowerShell with:
#   irm https://play.rove.wtf/diag.ps1 | iex
# It writes one file, rove-diagnostics-<date>.json, on your Desktop and shows
# it in File Explorer. Drop that file on https://play.rove.wtf/report and the
# report fills itself in.
#
# What it collects: your system (Windows version, processor, memory, free
# disk), whether Rove is installed and running and its version, the size of
# Rove's own files, Rove's recent crashes from the Windows event log, and
# whether Rove's and Roblox's servers answer. What it never reads: your
# accounts, cookies, passwords, scripts, browser or anything outside Rove.
# Your user name and profile folder are blanked out. Nothing is sent anywhere:
# you choose whether to upload the file.
& {
  $ErrorActionPreference = 'SilentlyContinue'
  $me = $env:USERNAME
  function Clean([string]$s) {
    if (-not $s) { return '' }
    $s = $s.Replace($env:USERPROFILE, '~')
    if ($me) { $s = $s -replace ('\\Users\\' + [regex]::Escape($me) + '(?=\\|$)'), '\Users\<user>' }
    $s = $s -replace '_\|WARNING:-DO-NOT-SHARE-THIS[^"\s]*', '<removed>'
    $s = $s -replace '\.ROBLOSECURITY[=:][^;"\s]*', '.ROBLOSECURITY=<removed>'
    return $s
  }
  $os = Get-CimInstance Win32_OperatingSystem
  $cpu = (Get-CimInstance Win32_Processor | Select-Object -First 1).Name
  $drive = Get-PSDrive -Name ($env:USERPROFILE.Substring(0, 1))
  $exe = @("$env:LOCALAPPDATA\Rove\Rove.exe", "$env:ProgramFiles\Rove\Rove.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1
  $version = ''
  if ($exe) { $version = (Get-Item $exe).VersionInfo.ProductVersion }
  $data = "$env:APPDATA\wtf.rove.desktop"
  $files = [ordered]@{}
  foreach ($f in 'settings.json', 'scripts.json', 'games.json', 'vault.bin') {
    if (Test-Path "$data\$f") { $files[$f] = (Get-Item "$data\$f").Length }
  }
  $net = @()
  foreach ($u in 'https://play.rove.wtf', 'https://149-28-67-232.sslip.io/health', 'https://www.roblox.com', 'https://apis.roblox.com', 'https://clientsettingscdn.roblox.com/v2/client-version/WindowsPlayer') {
    $sw = [Diagnostics.Stopwatch]::StartNew(); $code = $null
    try { $code = [int](Invoke-WebRequest -Uri $u -UseBasicParsing -TimeoutSec 8 -Method Head).StatusCode }
    catch { if ($_.Exception.Response) { $code = [int]$_.Exception.Response.StatusCode } }
    $net += [ordered]@{ host = ([uri]$u).Host; status = $code; ms = [int]$sw.ElapsedMilliseconds }
  }
  $crashes = @()
  $events = Get-WinEvent -FilterHashtable @{ LogName = 'Application'; Id = 1000, 1001, 1026 } -MaxEvents 300 |
    Where-Object { $_.Message -match 'Rove\.exe|rove-session-worker|rove\.exe|rove-terminal' } | Select-Object -First 5
  foreach ($e in $events) {
    $text = Clean $e.Message
    if ($text.Length -gt 16000) { $text = $text.Substring(0, 16000) }
    $crashes += [ordered]@{ name = "event $($e.Id) $($e.ProviderName)"; time = $e.TimeCreated.ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ'); text = $text }
  }
  $cli = ''
  $rove = Get-Command rove -ErrorAction SilentlyContinue
  if ($rove) { $cli = (& $rove.Source --version 2>$null | Select-Object -First 1) }
  $report = [ordered]@{
    rove_diagnostics = 1
    created = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
    platform = 'windows'
    os = "$($os.Caption) $($os.Version) (build $($os.BuildNumber))"
    arch = $env:PROCESSOR_ARCHITECTURE
    cpu = $cpu
    memory_mb = [int]($os.TotalVisibleMemorySize / 1024)
    disk_free_mb = [int]($drive.Free / 1MB)
    app = [ordered]@{
      installed = [bool]$exe
      version = $version
      running = [bool](Get-Process -Name Rove)
      workers_running = @(Get-Process | Where-Object { $_.ProcessName -like 'rove-session-worker*' }).Count
      cli = Clean "$cli"
    }
    files = $files
    network = $net
    crashes = $crashes
  }
  $desktop = [Environment]::GetFolderPath('Desktop')
  if (-not $desktop -or -not (Test-Path $desktop)) { $desktop = Join-Path $env:USERPROFILE 'Downloads' }
  if (-not (Test-Path $desktop)) { $desktop = $env:USERPROFILE }
  $file = Join-Path $desktop ("rove-diagnostics-" + (Get-Date -Format 'yyyyMMdd-HHmm') + ".json")
  $report | ConvertTo-Json -Depth 6 | Set-Content -Path $file -Encoding UTF8
  Write-Host ""
  Write-Host "  Saved: $(Clean $file)"
  Write-Host "  Drop it on https://play.rove.wtf/report and the report fills itself in."
  Write-Host "  (It has no accounts, cookies or passwords in it. Open it to see everything it holds.)"
  Write-Host ""
  Start-Process explorer.exe -ArgumentList "/select,`"$file`""
}
