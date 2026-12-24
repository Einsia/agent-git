$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
# A runner can accept both queues. Its own tags, not the queue selected by the router,
# identify the network route. Each download phase chooses its working source independently.
$official = 'https://static.rust-lang.org'
$mirror = 'https://rsproxy.cn'
$servers = @($official, $mirror)
if ($env:CI_RUNNER_TAGS -match '"vida-windows-desktop"' -and $env:CI_RUNNER_TAGS -notmatch '"agentgit-cli-windows"') {
    $servers = @($mirror, $official)
}
$env:CARGO_HOME = Join-Path $PWD '.cache/cargo'
$env:RUSTUP_HOME = Join-Path $PWD '.cache/rustup'
$env:PATH = "$env:CARGO_HOME\bin;$env:PATH"
$rustup = Join-Path $env:CARGO_HOME 'bin/rustup.exe'
if (-not (Test-Path $rustup)) {
    $bootstrap = Join-Path $PWD '.cache/rustup-bootstrap'
    New-Item -ItemType Directory -Force $bootstrap | Out-Null
    $installer = Join-Path $bootstrap 'rustup-init.exe'
    $checksum = '88d8258dcf6ae4f7a80c7d1088e1f36fa7025a1cfd1343731b4ee6f385121fc0'
    # Neither source can select the installer: only the pinned digest may run.
    $verified = $false
    foreach ($server in $servers) {
        $root = "$server/rustup"
        & curl.exe --fail --silent --show-error --location --proto '=https' --proto-redir '=https' `
            --retry 3 --retry-all-errors --connect-timeout 20 --max-time 180 `
            "$root/archive/1.28.2/x86_64-pc-windows-msvc/rustup-init.exe" --output $installer
        if ($LASTEXITCODE -eq 0 -and
            (Get-FileHash $installer -Algorithm SHA256).Hash.ToLowerInvariant() -eq $checksum) {
            $verified = $true
            break
        }
        Write-Warning "rustup-init from $root is unreachable or does not match the pinned official release"
    }
    if (-not $verified) { throw 'Unable to download the pinned official Rust installer' }
    & $installer -y --no-modify-path --default-toolchain none --default-host x86_64-pc-windows-msvc --profile minimal
    if ($LASTEXITCODE -ne 0) { throw 'Job-local Rust bootstrap failed' }
}
$target = 'x86_64-pc-windows-msvc'
$installed = $false
foreach ($server in $servers) {
    $env:RUSTUP_DIST_SERVER = $server
    $env:RUSTUP_UPDATE_ROOT = "$server/rustup"
    Write-Host "Installing pinned Windows toolchain from $server"
    foreach ($attempt in 1..3) {
        & $rustup toolchain install --no-self-update
        if ($LASTEXITCODE -eq 0) { & $rustup target add $target }
        if ($LASTEXITCODE -eq 0) { $installed = $true; break }
        if ($attempt -lt 3) { Start-Sleep -Seconds (15 * $attempt) }
    }
    if ($installed) { break }
    Write-Warning "Rust toolchain installation from $server failed"
}
if (-not $installed) { throw 'Rust toolchain installation failed' }

# Keep the successful source selected for nextest, bundled builds and packaging.
$cargoConfig = Join-Path $env:CARGO_HOME 'config.toml'
foreach ($server in $servers) {
    $config = "[net]`ngit-fetch-with-cli = true`nretry = 1`n[http]`ntimeout = 20`n"
    $source = 'crates.io'
    if ($server -eq $mirror) {
        $source = 'rsproxy'
        $config += @"
[source.crates-io]
replace-with = "rsproxy-sparse"
[source.rsproxy-sparse]
registry = "sparse+$mirror/index/"
"@
    }
    [System.IO.File]::WriteAllText($cargoConfig, $config)
    Write-Host "Fetching locked Windows dependencies from $source"
    & cargo fetch --locked --target $target
    if ($LASTEXITCODE -eq 0) { return }
    if ($server -eq $servers[0]) { Write-Warning "Cargo fetch from $source failed; retrying locked dependencies from the alternate source" }
}
throw 'Locked Windows dependency fetch failed on both sources'
