<#
.SYNOPSIS
Installs or fast-forwards the native Roster CLI for the current Windows user.
.DESCRIPTION
Run in PowerShell 7 with Git and the native MSVC tools. Set ROSTER_NO_PROFILE=1
to skip registry changes, for example in a disposable test installation.
#>
if ($PSVersionTable.PSVersion.Major -lt 7) {
  throw 'Open PowerShell 7 (pwsh) and rerun the installer.'
}
$ErrorActionPreference = 'Stop'

$UserHome = $env:USERPROFILE
$MachineHome = if ($env:ROSTER_MACHINE_HOME) { $env:ROSTER_MACHINE_HOME } else { $UserHome }
$RosterHome = Join-Path $MachineHome '.roster'
$InstallDir = if ($env:ROSTER_INSTALLATION_ROOT) { $env:ROSTER_INSTALLATION_ROOT } else { Join-Path $RosterHome 'installation' }
$BinDir = Join-Path $RosterHome 'bin'
$DotnetTools = Join-Path $UserHome '.dotnet\tools'
$RepoUrl = 'https://github.com/R4yHarris/github-agent-roster.git'

function Invoke-InstallStep {
  param([Parameter(Mandatory)][string]$Program, [Parameter(Mandatory)][string[]]$Arguments)
  & $Program @Arguments
  if ($LASTEXITCODE -ne 0) {
    throw "$Program $($Arguments[0]) failed (exit $LASTEXITCODE). Resolve the error above and rerun the installer."
  }
}

$Architecture = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
$RustHost = switch ($Architecture) {
  'Arm64' { 'aarch64-pc-windows-msvc' }
  'X64' { 'x86_64-pc-windows-msvc' }
  default { throw "Unsupported Windows architecture: $Architecture. Use x64 or ARM64." }
}

function Get-RosterRustToolchain {
  $roots = @()
  if ($env:RUSTUP_HOME) { $roots += $env:RUSTUP_HOME }
  if ($env:ROSTER_CARGO -and (Test-Path -LiteralPath $env:ROSTER_CARGO -PathType Leaf)) {
    $bin = Split-Path -Parent $env:ROSTER_CARGO
    $tc = Split-Path -Parent $bin
    $toolchains = Split-Path -Parent $tc
    if ((Split-Path -Leaf $toolchains) -eq 'toolchains') { $roots += (Split-Path -Parent $toolchains) }
  }
  if ($env:CARGO_HOME) {
    $parent = Split-Path -Parent $env:CARGO_HOME
    $roots += (Join-Path $parent '.rustup'), (Join-Path $parent 'rustup')
  }
  $roots += (Join-Path $UserHome '.rustup'), (Join-Path $UserHome 'rustup')
  foreach ($drive in (Get-PSDrive -PSProvider FileSystem | Where-Object { $_.Name.Length -eq 1 })) {
    $roots += (Join-Path $drive.Root '.rustup'), (Join-Path $drive.Root 'rustup')
  }
  $installed = @()
  foreach ($root in ($roots | Where-Object { $_ } | Select-Object -Unique)) {
    $dir = Join-Path $root 'toolchains'
    if (-not (Test-Path -LiteralPath $dir -PathType Container)) { continue }
    foreach ($tc in (Get-ChildItem -LiteralPath $dir -Directory -ErrorAction SilentlyContinue)) {
      $cargo = Join-Path $tc.FullName 'bin\cargo.exe'
      $rustc = Join-Path $tc.FullName 'bin\rustc.exe'
      if ((Test-Path -LiteralPath $cargo -PathType Leaf) -and (Test-Path -LiteralPath $rustc -PathType Leaf)) {
        $installed += [pscustomobject]@{ Root=$root; Name=$tc.Name; Cargo=$cargo; Rustc=$rustc }
      }
    }
  }
  if (-not $installed) {
    if ($env:RUSTUP_HOME -like '*session-state*') { $env:RUSTUP_HOME = Join-Path $UserHome '.rustup' }
    if ($env:CARGO_HOME -like '*session-state*') { $env:CARGO_HOME = Join-Path $UserHome '.cargo' }
    return $null
  }
  $chosen = $null
  if ($env:RUSTUP_TOOLCHAIN) {
    $chosen = $installed | Where-Object { $_.Name -eq $env:RUSTUP_TOOLCHAIN -or $_.Name -like "$($env:RUSTUP_TOOLCHAIN)-$RustHost" } | Select-Object -First 1
  }
  if (-not $chosen) {
    foreach ($root in ($installed.Root | Select-Object -Unique)) {
      $settings = Join-Path $root 'settings.toml'
      if (Test-Path -LiteralPath $settings -PathType Leaf) {
        $default = Get-Content -LiteralPath $settings | Where-Object { $_ -match '^\s*default_toolchain\s*=' } | Select-Object -First 1
        if ($default -match '=\s*["'']?([^"''\s]+)') {
          $chosen = $installed | Where-Object { $_.Root -eq $root -and $_.Name -eq $Matches[1] } | Select-Object -First 1
          if ($chosen) { break }
        }
      }
    }
  }
  if (-not $chosen) { $chosen = $installed | Where-Object { $_.Name -eq "stable-$RustHost" } | Select-Object -First 1 }
  if (-not $chosen) { $chosen = $installed | Where-Object { $_.Name -like 'stable-*' } | Select-Object -First 1 }
  if (-not $chosen) { $chosen = $installed | Select-Object -First 1 }
  $cargoHome = Join-Path (Split-Path -Parent $chosen.Root) '.cargo'
  if (-not (Test-Path -LiteralPath $cargoHome -PathType Container)) {
    $cargoHome = Join-Path (Split-Path -Parent $chosen.Root) 'cargo'
  }
  if (Test-Path -LiteralPath $cargoHome -PathType Container) { $env:CARGO_HOME = $cargoHome }
  $env:RUSTUP_HOME = $chosen.Root
  $env:RUSTUP_TOOLCHAIN = $chosen.Name
  $env:RUSTC = $chosen.Rustc
  $env:PATH = "$(Split-Path -Parent $chosen.Cargo);$env:PATH"
  if ($env:RUSTFLAGS -and $env:RUSTFLAGS -match 'dlltool=([^ ]+)') {
    $dlltool = $Matches[1].Trim('"', "'")
    if ($dlltool -like '*session-state*' -and -not (Test-Path -LiteralPath $dlltool -PathType Leaf)) {
      Write-Warning 'Ignoring stale session-local RUSTFLAGS for this installation.'
      Remove-Item -LiteralPath Env:\RUSTFLAGS
    }
  }
  return $chosen
}

Write-Host "=== github-agent-roster installer (Windows $Architecture) ===" -ForegroundColor Cyan
if (-not (Get-Command git -CommandType Application -ErrorAction SilentlyContinue)) {
  throw 'Install Git for Windows (winget install Git.Git), reopen PowerShell and retry.'
}
if ($env:ROSTER_PREBUILT_EXE -and -not (Test-Path -LiteralPath $env:ROSTER_PREBUILT_EXE -PathType Leaf)) {
  throw 'ROSTER_PREBUILT_EXE does not name a file.'
}
foreach ($Name in 'ROSTER_CARGO','ROSTER_NODE20') {
  $Image = [Environment]::GetEnvironmentVariable($Name)
  if ($Image -and -not (Test-Path -LiteralPath $Image -PathType Leaf)) {
    Write-Warning "$Name points to a missing executable. Ignoring it for setup; repair or unset it in your profile."
    Remove-Item -LiteralPath "Env:\$Name"
  }
}

$ResolvedRust = Get-RosterRustToolchain
$CargoExe = if ($ResolvedRust) { $ResolvedRust.Cargo } elseif ($env:ROSTER_CARGO -and (Test-Path -LiteralPath $env:ROSTER_CARGO -PathType Leaf)) { $env:ROSTER_CARGO } else { $null }
$CargoBin = Join-Path $UserHome '.cargo\bin'
if (-not $env:ROSTER_PREBUILT_EXE -and -not $CargoExe -and -not (Get-Command cargo -CommandType Application -ErrorAction SilentlyContinue)) {
  if (-not (Test-Path (Join-Path $CargoBin 'cargo.exe'))) {
    if ([Console]::IsInputRedirected -or (Read-Host "Install Rust ($RustHost) for your user? [y/N]") -notin 'y','yes') {
      throw "Rust installation declined. Install Rust for $RustHost and the matching MSVC C++ build tools, then retry."
    }
    $RustupInit = Join-Path $env:TEMP "rustup-init-$([guid]::NewGuid()).exe"
    $Uri = "https://static.rust-lang.org/rustup/dist/$RustHost/rustup-init.exe"
    try {
      Invoke-WebRequest -Uri $Uri -OutFile $RustupInit -TimeoutSec 20
      Invoke-WebRequest -Uri "$Uri.sha256" -OutFile "$RustupInit.sha256" -TimeoutSec 20
      if ((Get-FileHash -LiteralPath $RustupInit).Hash -ne (Get-Content -Raw "$RustupInit.sha256").Trim()) {
        throw 'Rust installer checksum mismatch.'
      }
      Invoke-InstallStep $RustupInit @('-y', '--default-host', $RustHost, '--profile', 'minimal')
    } finally {
      foreach ($TempFile in @($RustupInit, "$RustupInit.sha256")) {
        if (Test-Path -LiteralPath $TempFile) { Remove-Item -LiteralPath $TempFile -Force }
      }
    }
  }
  $env:PATH = "$CargoBin;$env:PATH"
}
if (-not $env:ROSTER_PREBUILT_EXE -and -not $ResolvedRust -and (Get-Command cargo -CommandType Application -ErrorAction SilentlyContinue)) {
  $null = & cargo --version 2>$null
  if ($LASTEXITCODE -ne 0) {
    if ([Console]::IsInputRedirected -or (Read-Host "No default Rust toolchain is configured. Install stable for your user? [y/N]") -notin 'y','yes') {
      throw 'No installed Rust default was found. Run rustup default stable or set RUSTUP_HOME and RUSTUP_TOOLCHAIN, then retry.'
    }
    Invoke-InstallStep rustup @('default','stable')
    $ResolvedRust = Get-RosterRustToolchain
    if ($ResolvedRust) { $CargoExe = $ResolvedRust.Cargo }
  }
}

New-Item -ItemType Directory -Force -Path $RosterHome | Out-Null
$Owner = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
Invoke-InstallStep icacls @($RosterHome, '/inheritance:r', '/grant:r', "*${Owner}:(OI)(CI)F") | Out-Null
foreach ($dir in @((Join-Path $RosterHome 'vault'), $BinDir, $DotnetTools)) {
  New-Item -ItemType Directory -Force -Path $dir | Out-Null
}
foreach ($Directory in @((Join-Path $RosterHome 'vault'), $BinDir)) {
  Invoke-InstallStep icacls @($Directory, '/inheritance:r', '/grant:r', "*${Owner}:(OI)(CI)F") | Out-Null
}

$ScriptSourceDir = if ($env:ROSTER_INSTALL_SOURCE) { $env:ROSTER_INSTALL_SOURCE } else { $null }
if (-not $ScriptSourceDir -and $PSScriptRoot -and (Test-Path (Join-Path $PSScriptRoot 'Cargo.toml'))) {
  $ScriptSourceDir = $PSScriptRoot
}

$GitArgs = @('-c', 'core.autocrlf=false', '-C', $InstallDir)
if ($ScriptSourceDir -and ((Resolve-Path -LiteralPath $ScriptSourceDir).Path -eq $InstallDir)) {
  Write-Host "-> Building existing source at $InstallDir..."
} elseif (Test-Path -LiteralPath (Join-Path $InstallDir '.git')) {
  Write-Host "-> Updating installation at $InstallDir..."
  if (-not (Test-Path -LiteralPath (Join-Path $InstallDir '.git') -PathType Container) -or
      (Invoke-InstallStep git ($GitArgs + 'branch','--show-current')) -ne 'main' -or
      (Invoke-InstallStep git ($GitArgs + 'status','--porcelain','--ignore-submodules=none'))) {
    throw 'Expected a clean main installation. Preserve your edits and select a separate ROSTER_INSTALLATION_ROOT.'
  }
  Invoke-InstallStep git ($GitArgs + 'fetch','--prune','origin','main')
  Invoke-InstallStep git ($GitArgs + 'merge-base','--is-ancestor','HEAD','FETCH_HEAD')
  Invoke-InstallStep git ($GitArgs + 'merge','--ff-only','FETCH_HEAD')
} elseif ($env:ROSTER_INSTALL_SOURCE) {
  Write-Host "-> Cloning local checkout $ScriptSourceDir into $InstallDir..."
  Invoke-InstallStep git @('-c','core.autocrlf=false','clone','--branch','main','--',$ScriptSourceDir,$InstallDir)
  Invoke-InstallStep git ($GitArgs + 'remote','set-url','origin',$RepoUrl)
} else {
  Write-Host "-> Cloning $RepoUrl into $InstallDir..."
  Invoke-InstallStep git @('-c','core.autocrlf=false','clone','--branch','main','--',$RepoUrl,$InstallDir)
}
Invoke-InstallStep git ($GitArgs + 'submodule','update','--init','--recursive')
$Contracts = Join-Path $InstallDir 'vendor\github-agent-contracts'
if (-not (Test-Path -LiteralPath (Join-Path $Contracts 'scripts\agent-pr.mjs') -PathType Leaf) -or
    (Invoke-InstallStep git @('-C',$Contracts,'rev-parse','HEAD')) -ne (Invoke-InstallStep git ($GitArgs + 'rev-parse','HEAD:vendor/github-agent-contracts'))) {
  throw 'Contracts checkout is incomplete or does not match its pin. Check the submodule and retry.'
}

$BuiltExe = $null
if ($env:ROSTER_PREBUILT_EXE -and (Test-Path $env:ROSTER_PREBUILT_EXE)) {
  $BuiltExe = $env:ROSTER_PREBUILT_EXE
} else {
  Write-Host '-> Building native Rust release binary (roster.exe)...'
  if (-not $CargoExe) { $CargoExe = (Get-Command cargo -CommandType Application -ErrorAction Stop).Source }
  Invoke-InstallStep $CargoExe @('build','--manifest-path',(Join-Path $InstallDir 'Cargo.toml'),'--target-dir',(Join-Path $InstallDir 'target'),'--release','--locked')
  $BuiltExe = Join-Path $InstallDir 'target\release\roster.exe'
}

if ((Invoke-InstallStep $BuiltExe @('--version')) -notmatch '^roster ') { throw 'Binary version check failed.' }
foreach ($dest in @((Join-Path $BinDir 'roster.exe'), (Join-Path $DotnetTools 'roster.exe'))) {
  $Stage = "$dest.$([guid]::NewGuid()).new"
  try {
    Copy-Item -LiteralPath $BuiltExe -Destination $Stage
    [System.IO.File]::Move($Stage, $dest, $true)
  } finally {
    if (Test-Path -LiteralPath $Stage) { Remove-Item -LiteralPath $Stage -Force }
  }
}

$Revision = Invoke-InstallStep git ($GitArgs + 'rev-parse','HEAD')
$Marker = Join-Path $RosterHome 'installed-revision'
$Stage = "$Marker.$([guid]::NewGuid()).new"
try {
  [System.IO.File]::WriteAllText($Stage, "$Revision`n")
  Invoke-InstallStep icacls @($Stage, '/inheritance:r', '/grant:r', "*${Owner}:F") | Out-Null
  [System.IO.File]::Move($Stage, $Marker, $true)
} finally {
  if (Test-Path -LiteralPath $Stage) { Remove-Item -LiteralPath $Stage -Force }
}

$SeedDir = if ($env:ROSTER_SEED_DIR -and (Test-Path $env:ROSTER_SEED_DIR)) {
  $env:ROSTER_SEED_DIR
} elseif ($ScriptSourceDir -and (Test-Path (Join-Path $ScriptSourceDir '.roster'))) {
  Join-Path $ScriptSourceDir '.roster'
} else {
  $null
}

$ConfigPath = Join-Path $RosterHome 'config.yml'
if (-not (Test-Path $ConfigPath)) {
  if ($SeedDir -and (Test-Path (Join-Path $SeedDir 'config.yml'))) {
    Copy-Item -Force (Join-Path $SeedDir 'config.yml') $ConfigPath
  } else {
    Copy-Item -Force (Join-Path $InstallDir 'roster.config.example.yml') $ConfigPath
  }
}
Invoke-InstallStep icacls @($ConfigPath, '/inheritance:r', '/grant:r', "*${Owner}:F") | Out-Null

$FleetPath = Join-Path $RosterHome 'fleet.yml'
if (-not (Test-Path $FleetPath)) {
  if ($SeedDir -and (Test-Path (Join-Path $SeedDir 'fleet.yml'))) {
    Copy-Item -Force (Join-Path $SeedDir 'fleet.yml') $FleetPath
  } else {
    Set-Content -Path $FleetPath -Value "profiles: []`n" -NoNewline
  }
}
Invoke-InstallStep icacls @($FleetPath, '/inheritance:r', '/grant:r', "*${Owner}:F") | Out-Null

$CapPath = Join-Path $RosterHome 'capabilities.yml'
if (-not (Test-Path $CapPath)) {
  if ($SeedDir -and (Test-Path (Join-Path $SeedDir 'capabilities.yml'))) {
    Copy-Item -Force (Join-Path $SeedDir 'capabilities.yml') $CapPath
  } else {
    Set-Content -Path $CapPath -Value "capabilities: []`n" -NoNewline
  }
}
Invoke-InstallStep icacls @($CapPath, '/inheritance:r', '/grant:r', "*${Owner}:F") | Out-Null

$GitPath = (Get-Command git -ErrorAction SilentlyContinue).Source
$Node20Path = $env:ROSTER_NODE20
if (-not $Node20Path) {
  $NvmNode20 = Get-ChildItem "$env:LOCALAPPDATA\nvm\v20.*\node.exe" -ErrorAction SilentlyContinue | Select-Object -Last 1
  if ($NvmNode20) { $Node20Path = $NvmNode20.FullName }
}
if (-not $CargoExe) { $CargoExe = (Get-Command cargo -CommandType Application -ErrorAction SilentlyContinue).Source }

if (($env:PATH -split ';')[0] -ne $BinDir) { $env:PATH = "$BinDir;$env:PATH" }
$env:ROSTER_MACHINE_HOME = $MachineHome
$env:ROSTER_INSTALLATION_ROOT = $InstallDir
if ($GitPath) { $env:ROSTER_GIT = $GitPath }
if ($Node20Path) { $env:ROSTER_NODE20 = $Node20Path }
if ($CargoExe) { $env:ROSTER_CARGO = $CargoExe }

if ($env:ROSTER_NO_PROFILE -ne '1') {
  $CurrentUserPath = (Get-ItemProperty -Path 'HKCU:\Environment' -Name 'Path' -ErrorAction SilentlyContinue).Path
  if ($CurrentUserPath -split ';' -notcontains $BinDir) {
    Set-ItemProperty -Path 'HKCU:\Environment' -Name 'Path' -Value "$BinDir;$CurrentUserPath"
  }
  foreach ($Name in 'ROSTER_MACHINE_HOME','ROSTER_INSTALLATION_ROOT','ROSTER_GIT','ROSTER_NODE20','ROSTER_CARGO') {
    $Value = [Environment]::GetEnvironmentVariable($Name)
    if ($Value) { Set-ItemProperty -Path 'HKCU:\Environment' -Name $Name -Value $Value }
  }
}

Write-Host ''
Write-Host "=== Machine-scoped configuration initialized in $RosterHome ===" -ForegroundColor Green
Write-Host "  Binary:        $(Join-Path $BinDir 'roster.exe')"
Write-Host "  Installation:  $InstallDir"
Write-Host "  Config:        $ConfigPath"
Write-Host "  Fleet:         $FleetPath"
Write-Host "  Capabilities:  $CapPath"
Write-Host "  Vault:         $(Join-Path $RosterHome 'vault')"
Write-Host ''
Push-Location -LiteralPath $InstallDir
try {
  Invoke-InstallStep (Join-Path $BinDir 'roster.exe') @('doctor')
  Write-Host ''
  Invoke-InstallStep (Join-Path $BinDir 'roster.exe') @('fleet','list')
} finally {
  Pop-Location
}
Write-Host ''
Write-Host "Next: 'roster onboard --discover' for setup, 'roster' to start, 'roster update --check' for updates." -ForegroundColor Cyan
