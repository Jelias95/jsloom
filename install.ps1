& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    $arch = $env:PROCESSOR_ARCHITEW6432
    if (!$arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
    if ($arch -ne 'AMD64') { throw 'JSLoom for Windows requires x64.' }

    $asset = 'jsl-windows-x86_64.exe'
    $release = 'https://github.com'
    if ($env:JSLOOM_MIRROR) {
        $mirror = $env:JSLOOM_MIRROR
        if ($mirror -notmatch '^https://[^/]' -or $mirror -match '[@?#\\]' -or
            ![Uri]::IsWellFormedUriString($mirror, [UriKind]::Absolute)) {
            throw 'Expected an HTTPS mirror without credentials, query or fragment.'
        }
        $release = $mirror.TrimEnd('/') + '/github.com'
    }
    $release += '/Jelias95/jsloom/releases'
    $network = @{}
    if ($env:JSLOOM_PROXY) { $network.Proxy = $env:JSLOOM_PROXY }
    $version = $env:JSLOOM_VERSION -replace '^v', ''
    if ($version) {
        if ($version -notmatch '^\d+\.\d+\.\d+$') { throw 'Expected JSLOOM_VERSION=x.y.z.' }
        $release += "/download/v$version"
    } else {
        $release += '/latest/download'
    }

    $bin = $env:JSLOOM_INSTALL_DIR
    if (!$bin) { $bin = Join-Path $env:LOCALAPPDATA 'Programs\JSLoom' }
    if ($bin -notmatch '^(?:[A-Za-z]:[\\/]|\\\\)') { throw 'JSLOOM_INSTALL_DIR must be an absolute path.' }
    $dest = Join-Path $bin 'jsl.exe'
    $old = Get-Item -LiteralPath $dest -Force -ErrorAction SilentlyContinue
    if ($old -and ($old.PSIsContainer -or ($old.Attributes -band [IO.FileAttributes]::ReparsePoint))) {
        throw "Refusing to replace $dest. Choose another JSLOOM_INSTALL_DIR."
    }
    $tmp = Join-Path $bin ([IO.Path]::GetRandomFileName())
    $null = New-Item -ItemType Directory -Path $tmp -Force
    try {
        $sums = Join-Path $tmp 'SHA256SUMS'
        $exe = Join-Path $tmp $asset
        Invoke-WebRequest @network -UseBasicParsing "$release/SHA256SUMS" -OutFile $sums
        Invoke-WebRequest @network -UseBasicParsing "$release/$asset" -OutFile $exe
        $pattern = '^([0-9a-f]{64})\s+' + [regex]::Escape($asset) + '$'
        $rows = @(Select-String -LiteralPath $sums -Pattern $pattern)
        if ($rows.Count -ne 1 -or (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash -ne $rows[0].Matches[0].Groups[1].Value) {
            throw "SHA-256 verification failed for $asset."
        }
        $installed = & $exe --version
        if ($LASTEXITCODE -ne 0 -or ($version -and $installed -ne "jsl $version")) {
            throw 'The downloaded jsl failed its version check.'
        }
        if ($old) {
            [IO.File]::Replace($exe, $dest, (Join-Path $tmp 'previous.exe'))
        } else {
            [IO.File]::Move($exe, $dest)
        }
    } finally {
        Remove-Item -Recurse -Force -LiteralPath $tmp
    }
    if (($env:Path -split ';')[0] -ne $bin) { $env:Path = "$bin;$env:Path" }
    Write-Host "Installed $installed at $dest"
    Write-Host "Add $bin to your user Path for future PowerShell sessions."
}
