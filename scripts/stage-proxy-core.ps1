#Requires -Version 7
# Use the same pinned CPA core for installers and portable builds. Never copy
# an arbitrary (possibly older) running instance from the user's app data.
param(
  [Parameter(Mandatory)][ValidateSet('windows','linux','darwin')][string]$Platform,
  [string]$ArchivePath
)
$ErrorActionPreference = 'Stop'
$version = '8.1.23'
$packages = @{
  windows = @('windows_amd64.zip', '7c8a392659ae2a7a68cc7a3ebee3c7f839710d5cb33c5c5312a783e551b999cf')
  linux = @('linux_amd64.tar.gz', '29bf9f8e78220c627e3bb04e7a9cded00daa0286e7cbdd6fb590abbd1d01ebb2')
  darwin = @('darwin_aarch64.tar.gz', 'f519c572bfaa06244e9ce9c2146255e6b628bd5f034138d8c983b2eb4b610619')
}
$suffix, $expected = $packages[$Platform]
$name = "CLIProxyAPI_${version}_$suffix"
$root = Split-Path -Parent $PSScriptRoot
if (-not $ArchivePath) {
  $cache = Join-Path $root 'target/proxy-archives'
  New-Item -ItemType Directory -Force -Path $cache | Out-Null
  $ArchivePath = Join-Path $cache $name
  if (-not (Test-Path -LiteralPath $ArchivePath) -or
      (Get-FileHash -LiteralPath $ArchivePath -Algorithm SHA256).Hash -ne $expected) {
    $url = "https://github.com/router-for-me/CLIProxyAPI/releases/download/v$version/$name"
    Invoke-WebRequest -Uri $url -OutFile $ArchivePath -MaximumRetryCount 2
  }
}
if ((Get-FileHash -LiteralPath $ArchivePath -Algorithm SHA256).Hash -ne $expected) {
  throw "SHA-256 mismatch for $name"
}
$dest = Join-Path $root "resources/proxy/$Platform"
New-Item -ItemType Directory -Force -Path $dest | Out-Null
if ($Platform -eq 'windows') {
  $zip = [IO.Compression.ZipFile]::OpenRead($ArchivePath)
  try {
    $entry = $zip.GetEntry('cli-proxy-api.exe')
    if (-not $entry) { throw "Missing cli-proxy-api.exe in $name" }
    [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, (Join-Path $dest 'CLIProxyAPI.exe'), $true)
  } finally { $zip.Dispose() }
} else {
  tar -xzf $ArchivePath -C $dest cli-proxy-api
  if ($LASTEXITCODE -ne 0) { throw "Failed to extract $name" }
  Move-Item -LiteralPath (Join-Path $dest 'cli-proxy-api') -Destination (Join-Path $dest 'CLIProxyAPI') -Force
  chmod +x (Join-Path $dest 'CLIProxyAPI')
  if ($LASTEXITCODE -ne 0) { throw 'Cannot set executable permissions' }
}
Write-Host "Staged CLIProxyAPI v$version ($Platform, SHA-256 verified)"
