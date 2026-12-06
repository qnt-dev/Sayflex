function Resolve-ReleaseToolPath {
    param(
        [string]$Name,
        [string]$ExplicitPath,
        [string[]]$DefaultCandidates,
        [string[]]$RequiredFiles
    )

    $explicit = -not [string]::IsNullOrWhiteSpace($ExplicitPath)
    $candidates = if ($explicit) { @($ExplicitPath) } else { $DefaultCandidates }
    foreach ($candidate in $candidates) {
        if ([string]::IsNullOrWhiteSpace($candidate)) { continue }
        $type = if ($RequiredFiles) { 'Container' } else { 'Leaf' }
        if (-not (Test-Path -LiteralPath $candidate -PathType $type)) { continue }
        $missing = $RequiredFiles | Where-Object {
            -not (Test-Path -LiteralPath (Join-Path $candidate $_) -PathType Leaf)
        }
        if (-not $missing) { return (Get-Item -LiteralPath $candidate).FullName }
    }

    if ($explicit) { throw "The explicit $Name path is missing or incomplete: $ExplicitPath" }
    throw "A complete $Name installation was not found."
}

function ConvertFrom-ReleaseToolchainPins([string]$Json) {
    $pins = @{}
    if ([string]::IsNullOrWhiteSpace($Json)) { return $pins }

    try { $parsed = ConvertFrom-Json -InputObject $Json -ErrorAction Stop }
    catch { throw "SAYFLEX_TOOLCHAIN_VERSIONS must be a JSON object: $($_.Exception.Message)" }
    if (-not $Json.TrimStart().StartsWith('{') -or $parsed -isnot [pscustomobject]) {
        throw 'SAYFLEX_TOOLCHAIN_VERSIONS must be a JSON object.'
    }
    $knownKeys = @(
        'rustc', 'cargo', 'msvc', 'msvc_compiler', 'windows_sdk', 'vc_redist', 'cuda', 'cuda_compiler',
        'vulkan_shader_tools', 'cmake', 'llvm', 'ninja', 'inno_setup', 'inno_setup_sha256', 'inno_setup_engine_sha256'
    )
    foreach ($property in $parsed.PSObject.Properties) {
        if ($property.Name -cnotin $knownKeys) { throw "Unknown toolchain key '$($property.Name)'." }
        if ($property.Value -isnot [string] -or [string]::IsNullOrWhiteSpace($property.Value)) {
            throw "Toolchain pin '$($property.Name)' must be a non-empty string."
        }
        $pins[$property.Name] = $property.Value
    }
    return $pins
}

function Assert-ReleaseToolchainPins {
    param([System.Collections.IDictionary]$Expected, [System.Collections.IDictionary]$Actual)

    foreach ($name in $Expected.Keys) {
        $actualVersion = [string]$Actual[$name]
        $expectedVersion = $Expected[$name]
        if ([string]::IsNullOrWhiteSpace($actualVersion)) {
            throw "Release toolchain $name is unavailable, expected '$expectedVersion'."
        }
        if ($actualVersion -cne $expectedVersion) {
            throw "Release toolchain $name is '$actualVersion', expected '$expectedVersion'."
        }
    }
}

function Get-ReleaseVisualStudioEnvironment {
    param([string]$Installation)

    $developerCommand = Join-Path $Installation 'Common7\Tools\VsDevCmd.bat'
    $defaultToolset = Join-Path $Installation 'VC\Auxiliary\Build\Microsoft.VCToolsVersion.default.txt'
    $msvcVersion = (Get-Content -LiteralPath $defaultToolset -Raw -ErrorAction Stop).Trim()
    if ($msvcVersion -notmatch '^\d+\.\d+\.\d+$' -or $developerCommand -match '[%!]') {
        throw 'The selected Visual Studio instance has an unsupported toolset version or installation path.'
    }
    # Use the same instance and default toolset as CMake's Visual Studio generator.
    $command = '"call "{0}" -arch=x64 -host_arch=x64 -vcvars_ver={1} >nul && set"' -f $developerCommand, $msvcVersion
    $output = & $env:ComSpec /d /s /c $command
    if ($LASTEXITCODE -ne 0) { throw 'The Visual Studio x64 developer environment could not be initialized.' }
    $variables = @{}
    foreach ($line in $output) {
        if ($line -match '^([^=]+)=(.*)$') { $variables[$Matches[1]] = $Matches[2] }
    }
    if ($variables.VCToolsVersion -cne $msvcVersion -or -not $variables.VCToolsInstallDir -or
        -not $variables.WindowsSDKVersion -or $variables.VSCMD_ARG_TGT_ARCH -ne 'x64') {
        throw 'The selected Visual Studio x64 toolset and Windows SDK could not be identified.'
    }
    return $variables
}

function Get-ReleaseToolVersionOutput {
    param([string]$Path, [string[]]$Arguments = @('--version'))

    $version = ((& $Path @Arguments) -join ' ').Trim()
    if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($version)) {
        throw "Could not identify the tool version: $Path"
    }
    return $version
}

function Resolve-ReleaseRustCompiler {
    param([string]$CargoPath, [string]$Workspace)

    Push-Location -LiteralPath $Workspace
    try {
        $configured = $env:RUSTC
        if ([string]::IsNullOrWhiteSpace($configured)) { $configured = $env:CARGO_BUILD_RUSTC }
        if (-not [string]::IsNullOrWhiteSpace($configured) -and
            -not [IO.Path]::IsPathRooted($configured) -and $configured -notmatch '[\\/]') {
            $application = Get-Command -Name ([WildcardPattern]::Escape($configured)) `
                -CommandType Application -ErrorAction SilentlyContinue
            if (-not $application) { throw "The explicit rustc command was not found: $configured" }
            $configured = $application.Source
        }

        # A compiler beside Cargo can be a rustup proxy. Resolve and probe it
        # from the same workspace used by Cargo so rust-toolchain.toml applies.
        Resolve-ReleaseToolPath rustc $configured @(
            (Join-Path (Split-Path -Parent $CargoPath) 'rustc.exe')
            (Get-Command rustc.exe -CommandType Application -ErrorAction SilentlyContinue).Source
        )
    } finally {
        Pop-Location
    }
}

function Resolve-ReleaseInnoCompiler {
    Resolve-ReleaseToolPath 'Inno Setup 6' $env:SAYFLEX_ISCC @(
        (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'),
        'C:\Program Files (x86)\Inno Setup 6\ISCC.exe'
    )
}

function Get-ReleaseInnoToolchain([string]$Path) {
    $compiler = Get-Item -LiteralPath $Path
    $toolchain = @{ inno_setup_sha256 = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant() }
    $version = $compiler.VersionInfo.ProductVersion
    if ($version -and $version -notmatch '^0(?:\.0)*$') { $toolchain.inno_setup = $version }
    $engine = Join-Path $compiler.DirectoryName 'ISCmplr.dll'
    if (Test-Path -LiteralPath $engine -PathType Leaf) {
        $toolchain.inno_setup_engine_sha256 = (Get-FileHash -LiteralPath $engine -Algorithm SHA256).Hash.ToLowerInvariant()
    }
    return $toolchain
}

Export-ModuleMember -Function Resolve-ReleaseToolPath, ConvertFrom-ReleaseToolchainPins, Assert-ReleaseToolchainPins,
    Get-ReleaseVisualStudioEnvironment, Get-ReleaseToolVersionOutput, Resolve-ReleaseRustCompiler,
    Resolve-ReleaseInnoCompiler, Get-ReleaseInnoToolchain
