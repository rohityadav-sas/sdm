# Smart Download Manager (SDM) installer for Windows (PowerShell 5.1+)
#   irm https://raw.githubusercontent.com/rohityadav-sas/sdm/main/scripts/install.ps1 | iex
#
# Environment:
#   NO_COLOR=1   disable colored output

# Everything runs in a child scope so nothing leaks into the caller's session
# when this is piped to iex. The file is ASCII-only on purpose: Unicode symbols
# are built from code points, so Windows PowerShell 5.1 can't mangle them.
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $repo = 'rohityadav-sas/sdm'
    $dir = Join-Path $env:LOCALAPPDATA 'Programs\sdm'
    $exe = Join-Path $dir 'sdm.exe'
    # The only Windows build; it also runs on ARM64 through emulation.
    $asset = 'sdm-windows-x86_64.exe'
    $base = "https://github.com/$repo/releases/latest/download"

    # -----------------------------------------------------------------------
    # Output styling (Unicode only where the terminal handles it)
    # -----------------------------------------------------------------------
    $useColor = -not $env:NO_COLOR
    $utf8 = ($PSVersionTable.PSVersion.Major -ge 6) -or [bool]$env:WT_SESSION -or ($env:TERM_PROGRAM -eq 'vscode')

    if ($utf8) {
        $symStep = [char]0x25B8; $symOk = [char]0x2713; $symErr = [char]0x2717; $symDot = [char]0x00B7
    }
    else {
        $symStep = '>'; $symOk = '+'; $symErr = 'x'; $symDot = '-'
    }
    $symWarn = '!'

    function Write-Part([string]$Text, [string]$Color) {
        if ($useColor -and $Color) { Write-Host $Text -NoNewline -ForegroundColor $Color }
        else { Write-Host $Text -NoNewline }
    }

    function Write-Banner {
        Write-Host ''
        if ($utf8) {
            $glyphs = @{ a = 0x250F; b = 0x2501; c = 0x2513; d = 0x257A; e = 0x2533; f = 0x2517; g = 0x251B; h = 0x2579; i = 0x2503; j = 0x253B }
            $rows = 'abcdecaec', 'fbc iiiii', 'fbgdjgh h'
            $art = foreach ($row in $rows) {
                -join ($row.ToCharArray() | ForEach-Object {
                        if ($glyphs.ContainsKey([string]$_)) { [char]$glyphs[[string]$_] } else { $_ }
                    })
            }
            Write-Part "  $($art[0])" 'Cyan'; Write-Host ''
            Write-Part "  $($art[1])" 'Cyan'; Write-Part '  Smart Download Manager' 'White'; Write-Host ''
            Write-Part "  $($art[2])" 'Cyan'; Write-Part '  installer for Windows' 'DarkGray'; Write-Host ''
        }
        else {
            Write-Part '  SDM' 'Cyan'; Write-Part '  Smart Download Manager' 'White'
            Write-Part '  installer for Windows' 'DarkGray'; Write-Host ''
        }
    }

    function Write-Step([string]$Text) { Write-Host ''; Write-Part "$symStep $Text" 'Cyan'; Write-Host '' }
    function Write-Info([string]$Text) { Write-Part "  $symDot" 'DarkGray'; Write-Host " $Text" }
    function Write-Ok([string]$Text) { Write-Part "  $symOk" 'Green'; Write-Host " $Text" }
    function Write-Warn([string]$Text) { Write-Part "  $symWarn" 'Yellow'; Write-Host " $Text" }
    function Write-Kv([string]$Key, [string]$Value) { Write-Part ('  ' + $Key.PadRight(10)) 'DarkGray'; Write-Host " $Value" }
    function Write-Fail([string]$Text) { Write-Host ''; Write-Part "$symErr sdm: error:" 'Red'; Write-Host " $Text" }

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
        Write-Banner

        # -------------------------------------------------------------------
        # Platform detection
        # -------------------------------------------------------------------
        Write-Step 'Detecting your system'
        $pa = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
        switch ($pa) {
            'AMD64' { $arch = 'x86_64' }
            'ARM64' { $arch = 'arm64 (runs the x86_64 build via emulation)' }
            default { throw "unsupported architecture: $pa" }
        }
        Write-Kv 'OS' 'windows'
        Write-Kv 'Arch' $arch
        Write-Kv 'Target' $exe
        if (Test-Path $exe) { Write-Info 'an existing install was found and will be replaced' }

        # -------------------------------------------------------------------
        # Download, verify, install
        # -------------------------------------------------------------------
        Write-Step "Downloading $asset"
        New-Item -ItemType Directory -Path $tmp | Out-Null
        Get-WithRetry "$base/$asset" "$tmp\$asset"

        Write-Step 'Verifying integrity'
        Get-WithRetry "$base/SHA256SUMS" "$tmp\SHA256SUMS"
        $line = Get-Content "$tmp\SHA256SUMS" | Where-Object { $_ -match " \*?$([regex]::Escape($asset))$" } | Select-Object -First 1
        if (-not $line) { throw "SHA256SUMS has no entry for $asset" }
        $expected = ($line -split '\s+')[0]
        if ((Get-FileHash "$tmp\$asset" -Algorithm SHA256).Hash -ne $expected) {
            throw 'checksum mismatch, refusing to install a corrupted download'
        }
        Write-Ok "SHA-256 verified ($($expected.Substring(0, 12).ToLower())...)"

        New-Item -ItemType Directory -Path $dir -Force | Out-Null
        Move-Item "$tmp\$asset" $exe -Force

        # -------------------------------------------------------------------
        # Desktop integration (sdm's own output is captured, shown only on failure)
        # -------------------------------------------------------------------
        Write-Step 'Setting up desktop integration'
        $prev = $ErrorActionPreference
        $ErrorActionPreference = 'Continue'
        $out = & $exe --install 2>&1 | Out-String
        $code = $LASTEXITCODE
        $ErrorActionPreference = $prev
        if ($code -ne 0) {
            Write-Host $out.Trim()
            throw 'desktop integration failed'
        }
        Write-Ok 'browser registration and extension files'

        # -------------------------------------------------------------------
        # PATH
        # -------------------------------------------------------------------
        $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
        $entries = @($userPath -split ';' | Where-Object { $_ })
        if ($entries -notcontains $dir) {
            Write-Step 'Updating PATH'
            [Environment]::SetEnvironmentVariable('Path', (($entries + $dir) -join ';'), 'User')
            Write-Ok "added $dir to your PATH"
            Write-Info 'restart other terminals to pick it up'
        }
        if (@($env:Path -split ';') -notcontains $dir) { $env:Path = "$env:Path;$dir" }

        # -------------------------------------------------------------------
        # Summary
        # -------------------------------------------------------------------
        Write-Host ''
        Write-Part "$symOk SDM is installed" 'Green'; Write-Host ''
        Write-Kv 'Location' $exe
        Write-Kv 'Run' 'sdm'
        Write-Host ''
    }
    catch {
        Write-Fail $_.Exception.Message
        return
    }
    finally {
        Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }
}