# Smart Download Manager (SDM) installer for Windows (PowerShell 5.1+)
#   irm https://raw.githubusercontent.com/rohityadav-sas/sdm/main/install.ps1 | iex

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$repo = 'rohityadav-sas/sdm'
$dir = Join-Path $env:LOCALAPPDATA 'Programs\sdm'
$exe = Join-Path $dir 'sdm.exe'
# The only Windows build; it also runs on ARM64 through emulation.
$asset = 'sdm-windows-x86_64.exe'
$base = "https://github.com/$repo/releases/latest/download"

function Fetch-WithRetry($url, $out) {
    for ($i = 0; $i -lt 4; $i++) {
        try {
            Invoke-WebRequest $url -OutFile $out -UseBasicParsing
            return
        }
        catch {
            if ($i -eq 3) { throw }
            Start-Sleep -Seconds 2
        }
    }
}

$tmp = Join-Path ([IO.Path]::GetTempPath()) ('sdm-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    Write-Host "Downloading $asset..."
    Fetch-WithRetry "$base/$asset" "$tmp\$asset"
    Fetch-WithRetry "$base/SHA256SUMS" "$tmp\SHA256SUMS"
    $line = Get-Content "$tmp\SHA256SUMS" | Where-Object { $_ -match " \*?$([regex]::Escape($asset))$" }
    if (-not $line) { throw "SHA256SUMS has no entry for $asset" }
    if ((Get-FileHash "$tmp\$asset" -Algorithm SHA256).Hash -ne ($line -split '\s+')[0]) { throw 'Checksum mismatch' }
    New-Item -ItemType Directory -Path $dir -Force | Out-Null
    Move-Item "$tmp\$asset" $exe -Force
}
finally {
    Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
}

# Browser registration and extension files.
$null = & $exe --install

$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
$entries = @($userPath -split ';' | Where-Object { $_ })
if ($entries -notcontains $dir) {
    [Environment]::SetEnvironmentVariable('Path', (($entries + $dir) -join ';'), 'User')
    Write-Host "Added $dir to your PATH. Restart other terminals to pick it up."
}
Write-Host "sdm installed. Run with: sdm"
