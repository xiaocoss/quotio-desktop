#Requires -Version 7
# Use the same pinned CPA core for installers and portable builds. Never copy
# an arbitrary (possibly older) running instance from the user's app data.
param(
  [Parameter(Mandatory)][ValidateSet('windows','linux','darwin')][string]$Platform,
  [string]$ArchivePath,
  [string]$IntelArchivePath
)
$ErrorActionPreference = 'Stop'
$version = '8.1.23'
$packages = @{
  windows = @('windows_amd64.zip', '7c8a392659ae2a7a68cc7a3ebee3c7f839710d5cb33c5c5312a783e551b999cf')
  linux = @('linux_amd64.tar.gz', '29bf9f8e78220c627e3bb04e7a9cded00daa0286e7cbdd6fb590abbd1d01ebb2')
  darwin = @('darwin_aarch64.tar.gz', 'f519c572bfaa06244e9ce9c2146255e6b628bd5f034138d8c983b2eb4b610619')
  darwinIntel = @('darwin_amd64.tar.gz', '9dfebec66113bc611c247cf805aef5d5c62194475e16c016c83cf25cc2a17d2f')
}
$root = Split-Path -Parent $PSScriptRoot
$cache = Join-Path $root 'target/proxy-archives'

function Get-VerifiedProxyArchive([string]$package, [string]$path) {
  $suffix, $expected = $packages[$package]
  $name = "CLIProxyAPI_${version}_$suffix"
  if (-not $path) {
    New-Item -ItemType Directory -Force -Path $cache | Out-Null
    $path = Join-Path $cache $name
    if (-not (Test-Path -LiteralPath $path) -or
        (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash -ne $expected) {
      $url = "https://github.com/router-for-me/CLIProxyAPI/releases/download/v$version/$name"
      Invoke-WebRequest -Uri $url -OutFile $path -MaximumRetryCount 2
    }
  }
  if ((Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash -ne $expected) {
    throw "SHA-256 mismatch for $name"
  }
  return $path
}

function Expand-ProxyArchive([string]$path, [string]$directory) {
  New-Item -ItemType Directory -Force -Path $directory | Out-Null
  tar -xzf $path -C $directory cli-proxy-api
  if ($LASTEXITCODE -ne 0) { throw "Failed to extract $path" }
  return Join-Path $directory 'cli-proxy-api'
}

$ArchivePath = Get-VerifiedProxyArchive $Platform $ArchivePath
$dest = Join-Path $root "resources/proxy/$Platform"
New-Item -ItemType Directory -Force -Path $dest | Out-Null
if ($Platform -eq 'windows') {
  $zip = [IO.Compression.ZipFile]::OpenRead($ArchivePath)
  try {
    $entry = $zip.GetEntry('cli-proxy-api.exe')
    if (-not $entry) { throw "Missing cli-proxy-api.exe in $ArchivePath" }
    [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, (Join-Path $dest 'CLIProxyAPI.exe'), $true)
  } finally { $zip.Dispose() }
} else {
  $binary = Join-Path $dest 'CLIProxyAPI'
  if ($Platform -eq 'darwin') {
    # Tauri combines the app executables only. Bundle both slices of the proxy as well.
    $IntelArchivePath = Get-VerifiedProxyArchive 'darwinIntel' $IntelArchivePath
    $arm = Expand-ProxyArchive $ArchivePath (Join-Path $cache 'darwin-arm64')
    $intel = Expand-ProxyArchive $IntelArchivePath (Join-Path $cache 'darwin-x86_64')
    lipo -create $arm $intel -output $binary
    if ($LASTEXITCODE -ne 0) { throw 'Cannot build universal macOS proxy' }
    lipo $binary -verify_arch arm64 x86_64
    if ($LASTEXITCODE -ne 0) { throw 'Missing architecture in macOS proxy' }
  } else {
    $source = Expand-ProxyArchive $ArchivePath $dest
    Move-Item -LiteralPath $source -Destination $binary -Force
  }
  chmod +x $binary
  if ($LASTEXITCODE -ne 0) { throw 'Cannot set executable permissions' }
}
Write-Host "Staged CLIProxyAPI v$version ($Platform, SHA-256 verified)"
