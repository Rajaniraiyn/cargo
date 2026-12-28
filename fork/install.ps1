# Installs this fork of Cargo for the current user, on Windows.
#
#   irm https://github.com/Rajaniraiyn/cargo/releases/latest/download/install.ps1 | iex
#   & ([scriptblock]::Create((irm https://github.com/Rajaniraiyn/cargo/releases/latest/download/install.ps1))) -Uninstall
#
# Everything is in the directory `%CARGO_HOME%\fork`, which goes first on PATH. What rustup
# installed isn't changed.
param(
    # Installs this version, and doesn't update it automatically.
    [string]$Version,
    # Only updates with `cargo self-update`.
    [switch]$NoAutoUpdate,
    # Doesn't change the user's PATH.
    [switch]$NoModifyPath,
    # Removes everything that this script added.
    [switch]$Uninstall
)
# In its own scope, because `iex` would keep the variables and settings in the user's terminal.
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $releases = if ($env:CARGO_FORK_RELEASES) { $env:CARGO_FORK_RELEASES } else { 'https://github.com/Rajaniraiyn/cargo/releases' }
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
    $dir = Join-Path $cargoHome 'fork'
    $bin = Join-Path $dir 'bin'

    # Unlike `[Environment]::SetEnvironmentVariable`, this keeps variables like `%USERPROFILE%`.
    function Set-ForkPath([bool]$Add) {
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
        $old = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
        $entries = @($old -split ';' | Where-Object { $_ -and $_ -ne $bin })
        if ($Add) { $entries = @($bin) + $entries }
        $new = $entries -join ';'
        if ($new -ne $old) {
            $key.SetValue('Path', $new, 'ExpandString')
            # Tells running programs about it, which only this method does.
            [Environment]::SetEnvironmentVariable('CARGO_FORK_INSTALL', $null, 'User')
        }
        $key.Close()
    }

    if ($Uninstall) {
        if (-not $NoModifyPath) { Set-ForkPath $false }
        if (Test-Path $dir) { Remove-Item $dir -Recurse -Force }
        Write-Host "Removed $dir. Compiled dependencies are still in $cargoHome\storage, which can be deleted."
        return
    }

    $architecture = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    $target = switch ($architecture) {
        'AMD64' { 'x86_64-pc-windows-msvc' }
        'ARM64' { 'aarch64-pc-windows-msvc' }
        default { throw "There are no releases for $architecture." }
    }
    $pinned = [bool]$Version
    $from = if ($pinned) { "$releases/download/v$($Version -replace '^v')" } else { "$releases/latest/download" }

    $work = Join-Path ([IO.Path]::GetTempPath()) "cargo-fork-$([Guid]::NewGuid())"
    New-Item -ItemType Directory $work | Out-Null
    try {
        Invoke-WebRequest -UseBasicParsing "$from/SHA256SUMS" -OutFile "$work\SHA256SUMS"
        $line = Get-Content "$work\SHA256SUMS" | Where-Object { $_ -match "^[0-9a-f]{64}  cargo-.+-$target\.tar\.gz$" }
        if (-not $line) { throw "This release doesn't support $target." }
        $checksum, $archive = $line -split '  '
        $Version = $archive -replace '^cargo-' -replace "-$target\.tar\.gz$"

        Write-Host "Downloading Cargo $Version"
        Invoke-WebRequest -UseBasicParsing "$releases/download/v$Version/$archive" -OutFile "$work\$archive"
        # `Get-FileHash` is missing if PowerShell 7 started Windows PowerShell.
        $hash = [Security.Cryptography.SHA256]::Create().ComputeHash([IO.File]::ReadAllBytes("$work\$archive"))
        if ([BitConverter]::ToString($hash).Replace('-', '') -ne $checksum) {
            throw 'The checksum is wrong, nothing was installed.'
        }
        & "$env:SystemRoot\System32\tar.exe" -xzf "$work\$archive" -C $work cargo.exe
        & "$work\cargo.exe" --version | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "This build of Cargo doesn't run on this system, nothing was installed." }

        New-Item -ItemType Directory $bin -Force | Out-Null
        # A running program can't be deleted, but renamed.
        Get-ChildItem $bin -Filter '.old-*' -Force | Remove-Item -Force -ErrorAction SilentlyContinue
        if (Test-Path "$bin\cargo.exe") { Move-Item "$bin\cargo.exe" "$bin\.old-$(Get-Random).exe" }
        Copy-Item "$work\cargo.exe" "$bin\cargo.exe"
        if ($pinned -or $NoAutoUpdate) { Remove-Item "$dir\auto-update" -ErrorAction SilentlyContinue }
        else { New-Item -ItemType File "$dir\auto-update" -Force | Out-Null }
        Write-Host "Installed $bin\cargo.exe"
    } finally {
        Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
    }

    if ($env:GITHUB_PATH) {
        # In GitHub Actions, for the following steps.
        Add-Content $env:GITHUB_PATH $bin
    } elseif ($NoModifyPath) {
        Write-Host "Put $bin first on PATH to use it."
    } else {
        Set-ForkPath $true
        $env:Path = "$bin;$env:Path"
        Write-Host "Added $bin to PATH. Restart other terminals to use it there."
    }
}
