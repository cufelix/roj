# roj installer for Windows: https://github.com/cufelix/roj
#   irm https://raw.githubusercontent.com/cufelix/roj/main/install.ps1 | iex
#   & ([scriptblock]::Create((irm https://raw.githubusercontent.com/cufelix/roj/main/install.ps1))) TICKET
# Arguments are those of `roj setup`. ROJ_BIN_DIR changes where the binary goes, ROJ_NO_SETUP=1 only installs it.
# Needs no administrator. Plain ASCII, because Windows PowerShell 5 guesses encodings.

function Install-Roj {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue' # the progress bar makes downloads many times slower
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor 3072 # TLS 1.2

    if (-not [Environment]::Is64BitOperatingSystem) { throw 'roj: no build for 32-bit Windows' }
    # Windows 11 on ARM runs this one too.
    $file = 'roj-windows-x86_64.exe'
    $url = if ($env:ROJ_URL) { $env:ROJ_URL } else { 'https://github.com/cufelix/roj/releases/latest/download' }
    $dir = if ($env:ROJ_BIN_DIR) { $env:ROJ_BIN_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\roj' }
    $dir = (New-Item -ItemType Directory -Force $dir).FullName
    $exe = Join-Path $dir 'roj.exe'
    $new = Join-Path $dir 'roj.new.exe'
    $sums = Join-Path $dir 'SHA256SUMS'

    try {
        Write-Host "Downloading $file"
        Invoke-WebRequest -UseBasicParsing "$url/$file" -OutFile $new
        Invoke-WebRequest -UseBasicParsing "$url/SHA256SUMS" -OutFile $sums
        $want = Get-Content $sums | ForEach-Object { $h, $f = $_ -split '\s+'; if ($f -eq $file) { $h } }
        $have = (Get-FileHash -Algorithm SHA256 $new).Hash
        if (-not $want -or $want -ne $have) { throw "roj: checksum of $file does not match, nothing was installed" }
        # A running program cannot be overwritten, but it can be renamed.
        Get-ChildItem $dir -Filter 'roj.old*.exe' | Remove-Item -Force -ErrorAction SilentlyContinue
        $old = Join-Path $dir "roj.old$(Get-Random).exe"
        if (Test-Path $exe) { Move-Item $exe $old }
        try { Move-Item $new $exe } catch { if (Test-Path $old) { Move-Item $old $exe }; throw }
    } finally {
        Remove-Item $new, $sums -Force -ErrorAction SilentlyContinue
    }
    # From here on programs run. With 'Stop' and 2>&1, PowerShell 5 would take their first message for a failure.
    $ErrorActionPreference = 'Continue'
    $version = & $exe --version
    if ($LASTEXITCODE -ne 0) { throw 'roj: the program does not start on this machine' }
    Write-Host "OK $version in $dir"

    # Read and written raw, otherwise entries like %USERPROFILE%\bin would lose their variable.
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
    $path = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
    if (($path -split ';') -notcontains $dir) {
        $key.SetValue('Path', ((@($path.TrimEnd(';'), $dir) | Where-Object { $_ }) -join ';'), 'ExpandString')
        # Setting any variable this way tells running programs to look again.
        [Environment]::SetEnvironmentVariable('ROJ_INSTALLER', $null, 'User')
        Write-Host "OK added to PATH, open a new terminal to use it elsewhere"
    }
    $key.Close()
    if (($env:Path -split ';') -notcontains $dir) { $env:Path += ";$dir" }

    if (-not $env:ROJ_NO_SETUP) {
        & $exe setup @args
        if ($LASTEXITCODE -ne 0) { throw 'roj: setup failed, see above' }
    }
}

# Last line, so that a half downloaded script does nothing.
Install-Roj @args
