# Installed-app smoke for the Windows desktop build (desktop.yml, every Windows target).
# Silently installs the NSIS package under -BundleDir, launches the *installed* shell with
# no TEKVRA_BIN so it must resolve the `tekvra.exe` sidecar beside itself, then asserts the
# shell stays up, owns a top-level window, has WebView2 processes, and spawned the sidecar
# within the launch window (tauri's window theme must keep tao off the blocking portal
# lookup). Exit code 1 on the first failed assertion.
param(
  [Parameter(Mandatory = $true)] [string] $BundleDir,
  [string] $ProductName = "Tekvra Desktop",
  [int] $WaitSeconds = 30,
  [int] $MaxLaunchSeconds = 20
)
$ErrorActionPreference = "Stop"

$installer = Get-ChildItem "$BundleDir/*-setup.exe" | Select-Object -First 1
if (-not $installer) { throw "no NSIS installer under $BundleDir" }
Write-Host "installing $($installer.Name) silently"
Start-Process -Wait -FilePath $installer.FullName -ArgumentList "/S"

$app = Join-Path $env:LOCALAPPDATA "$ProductName/tekvra-desktop.exe"
if (-not (Test-Path $app)) { throw "installed shell not found at $app" }
Get-ChildItem (Split-Path $app) | Select-Object Name, Length | Format-Table -AutoSize | Out-String | Write-Host

Remove-Item Env:TEKVRA_BIN -ErrorAction SilentlyContinue
$started = Get-Date
$shell = Start-Process -PassThru $app
$sidecar = $null
$deadline = $started.AddSeconds($WaitSeconds)
while ((Get-Date) -lt $deadline) {
  $shell.Refresh()
  if ($shell.HasExited) { throw "tekvra-desktop exited early with code $($shell.ExitCode)" }
  $sidecar = Get-CimInstance Win32_Process -Filter "Name = 'tekvra.exe'" |
    Where-Object { $_.ParentProcessId -eq $shell.Id } | Select-Object -First 1
  if ($sidecar) { break }
  Start-Sleep -Milliseconds 500
}
$elapsed = ((Get-Date) - $started).TotalSeconds
Write-Host "sidecar appeared after $([math]::Round($elapsed, 1)) s"

try {
  if (-not $sidecar) { throw "sidecar backend was not launched: resolve_binary missed it" }
  if ($elapsed -gt $MaxLaunchSeconds) {
    throw "the sidecar took $([math]::Round($elapsed, 1)) s to appear (limit $MaxLaunchSeconds s): the window build blocked"
  }

  $title = ""
  while (((Get-Date) - $started).TotalSeconds -lt $WaitSeconds) {
    $shell.Refresh()
    $title = $shell.MainWindowTitle
    if ($title) { break }
    Start-Sleep -Milliseconds 500
  }
  Write-Host "window title: '$title'"
  if (-not $title) { throw "the installed shell owns no top-level window" }

  $webviews = (Get-Process msedgewebview2 -ErrorAction SilentlyContinue | Measure-Object).Count
  Write-Host "webview2 processes: $webviews"
  if ($webviews -lt 1) { throw "no WebView2 process: the webview did not start" }
} finally {
  Stop-Process -Id $shell.Id -Force -ErrorAction SilentlyContinue
  if ($sidecar) { Stop-Process -Id $sidecar.ProcessId -Force -ErrorAction SilentlyContinue }
}
Write-Host "smoke: ok"
