# Smart Download Manager (SDM) installer for Windows (PowerShell 5.1+)
#   irm https://raw.githubusercontent.com/rohityadav-sas/sdm/main/scripts/install.ps1 | iex
#
# Environment:
#   NO_COLOR=1   disable colored output

& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $repo = 'rohityadav-sas/sdm'
    $dir = Join-Path $env:LOCALAPPDATA 'Programs\sdm'
    $exe = Join-Path $dir 'sdm.exe'
    $asset = 'sdm-windows-x86_64.exe'
    $base = "https://github.com/$repo/releases/latest/download"

    $useColor = -not $env:NO_COLOR
    $utf8 = ($PSVersionTable.PSVersion.Major -ge 6) -or [bool]$env:WT_SESSION -or ($env:TERM_PROGRAM -eq 'vscode')
    if ($utf8) {
        $symStep = [char]0x25B8; $symOk = [char]0x2713; $symErr = [char]0x2717
    }
    else {
        $symStep = '>'; $symOk = '+'; $symErr = 'x'
    }
    $symWarn = '!'

    function Write-Part([string]$Text, [string]$Color) {
        if ($useColor -and $Color) { Write-Host $Text -NoNewline -ForegroundColor $Color }
        else { Write-Host $Text -NoNewline }
    }
    function Write-Step([string]$Text) { Write-Part "$symStep $Text" 'Cyan'; Write-Host '' }
    function Write-Warn([string]$Text) { Write-Part "  $symWarn" 'Yellow'; Write-Host " $Text" }
    function Write-Kv([string]$Key, [string]$Value) { Write-Part ('  ' + $Key.PadRight(10)) 'DarkGray'; Write-Host " $Value" }
    function Write-Fail([string]$Text) { Write-Part "$symErr sdm: error:" 'Red'; Write-Host " $Text" }

    function Get-SdmVersion([string]$Path) {
        if (-not (Test-Path $Path)) { return '' }
        try {
            $v = (& $Path --version 2>$null | Out-String).Trim()
            if ($v -match '^sdm\s+(\S+)$') { return $Matches[1] }
        }
        catch {}
        return ''
    }

    function Get-WithRetry([string]$Url, [string]$OutFile) {
        for ($i = 1; $i -le 4; $i++) {
            try {
                Invoke-WebRequest $Url -OutFile $OutFile -UseBasicParsing
                return
            }
            catch {
                if ($i -eq 4) { throw }
                Write-Warn "download failed, retrying ($i/3) in 2s..."
                Start-Sleep -Seconds 2
            }
        }
    }

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ('sdm-' + [guid]::NewGuid().ToString('N'))
    try {
        $pa = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
        if ($pa -ne 'AMD64' -and $pa -ne 'ARM64') { throw "unsupported architecture: $pa" }
        $oldVer = Get-SdmVersion $exe

        Write-Step "Downloading $asset"
        New-Item -ItemType Directory -Path $tmp | Out-Null
        Get-WithRetry "$base/$asset" "$tmp\$asset"

        Get-WithRetry "$base/SHA256SUMS" "$tmp\SHA256SUMS"
        $line = Get-Content "$tmp\SHA256SUMS" | Where-Object { $_ -match " \*?$([regex]::Escape($asset))$" } | Select-Object -First 1
        if (-not $line) { throw "SHA256SUMS has no entry for $asset" }
        $expected = ($line -split '\s+')[0]
        if ((Get-FileHash "$tmp\$asset" -Algorithm SHA256).Hash -ne $expected) {
            throw 'checksum mismatch, refusing to install a corrupted download'
        }

        New-Item -ItemType Directory -Path $dir -Force | Out-Null
        Move-Item "$tmp\$asset" $exe -Force

        $prev = $ErrorActionPreference
        $ErrorActionPreference = 'Continue'
        $out = & $exe --install 2>&1 | Out-String
        $code = $LASTEXITCODE
        $ErrorActionPreference = $prev
        if ($code -ne 0) {
            Write-Host $out.Trim()
            throw 'desktop integration failed'
        }

        $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
        $entries = @($userPath -split ';' | Where-Object { $_ })
        $pathAdded = $false
        if ($entries -notcontains $dir) {
            [Environment]::SetEnvironmentVariable('Path', (($entries + $dir) -join ';'), 'User')
            $pathAdded = $true
        }
        if (@($env:Path -split ';') -notcontains $dir) { $env:Path = "$env:Path;$dir" }

        $newVer = Get-SdmVersion $exe
        $verPart = if ($newVer) { " v$newVer" } else { '' }
        $note = if ($oldVer -and $newVer -and $oldVer -ne $newVer) { " (updated from v$oldVer)" } else { '' }
        Write-Part "$symOk SDM$verPart installed$note" 'Green'; Write-Host ''
        Write-Kv 'Location' $exe
        Write-Kv 'Run' 'sdm'
        if ($pathAdded) {
            Write-Warn 'added install folder to PATH; restart existing terminals to pick it up'
        }
    }
    catch {
        Write-Fail $_.Exception.Message
        return
    }
    finally {
        Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }
}
