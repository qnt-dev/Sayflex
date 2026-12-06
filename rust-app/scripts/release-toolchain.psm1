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
        'vulkan_shader_tools', 'cmake', 'llvm', 'ninja', 'inno_setup', 'inno_setup_sha256',
        'inno_setup_engine_sha256', 'inno_setup_inputs_sha256'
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

function Resolve-ReleaseCudaToolkit {
    [CmdletBinding()]
    param(
        [string]$ExplicitPath = $env:CUDA_PATH,
        [string]$DefaultRoot = (Join-Path $env:ProgramFiles 'NVIDIA GPU Computing Toolkit\CUDA'),
        [switch]$RequireCompiler
    )

    $explicit = -not [string]::IsNullOrWhiteSpace($ExplicitPath)
    $candidates = if ($explicit) {
        @($ExplicitPath)
    } else {
        Get-ChildItem -LiteralPath $DefaultRoot -Directory -ErrorAction SilentlyContinue |
            Sort-Object Name -Descending |
            Select-Object -ExpandProperty FullName
    }

    $requiredDlls = 'cublas64_13.dll', 'cublasLt64_13.dll', 'cudart64_13.dll'
    foreach ($candidate in $candidates) {
        if (-not (Test-Path -LiteralPath $candidate -PathType Container)) { continue }
        $root = (Get-Item -LiteralPath $candidate).FullName
        $compiler = Join-Path $root 'bin\nvcc.exe'
        # An explicit path must identify a toolkit, not a downloaded runtime
        # directory. Standalone validation may still use the standard root.
        if (($explicit -or $RequireCompiler) -and -not (Test-Path -LiteralPath $compiler -PathType Leaf)) {
            continue
        }
        foreach ($layout in 'bin\x64', 'bin') {
            $runtime = Join-Path $root $layout
            $missing = $requiredDlls | Where-Object {
                -not (Test-Path -LiteralPath (Join-Path $runtime $_) -PathType Leaf)
            }
            if (-not $missing) {
                return [pscustomobject]@{
                    Root = $root
                    CompilerPath = $compiler
                    RuntimeDirectory = $runtime
                }
            }
        }
    }

    if ($explicit) {
        throw "The explicit CUDA Toolkit path lacks nvcc.exe or the x64 CUDA 13 runtime DLLs: $ExplicitPath"
    }
    throw 'A CUDA 13 Toolkit with the runtime DLLs required for release validation was not found.'
}

function Resolve-ReleaseInnoCompiler {
    Resolve-ReleaseToolPath 'Inno Setup 6' $env:SAYFLEX_ISCC @(
        (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'),
        'C:\Program Files (x86)\Inno Setup 6\ISCC.exe'
    )
}

function Get-ReleaseInnoToolchain([string]$Path, [string]$InstallerScript) {
    $compiler = Get-Item -LiteralPath $Path
    $toolchain = @{ inno_setup_sha256 = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant() }
    $version = $compiler.VersionInfo.ProductVersion
    if ($version -and $version -notmatch '^0(?:\.0)*$') { $toolchain.inno_setup = $version }
    $engine = Join-Path $compiler.DirectoryName 'ISCmplr.dll'
    if (Test-Path -LiteralPath $engine -PathType Leaf) {
        $toolchain.inno_setup_engine_sha256 = (Get-FileHash -LiteralPath $engine -Algorithm SHA256).Hash.ToLowerInvariant()
    }
    if ($InstallerScript) {
        $toolchain.inno_setup_inputs_sha256 = Get-ReleaseInnoInputHash $compiler.DirectoryName $InstallerScript
    }
    return $toolchain
}

function Get-ReleaseInnoInputHash([string]$CompilerDirectory, [string]$InstallerScript) {
    $scriptText = Get-Content -LiteralPath $InstallerScript -Raw
    $root = [IO.Path]::GetFullPath($CompilerDirectory).TrimEnd('\', '/') + '\'
    $inputs = @('ISPP.dll', 'ISPPBuiltins.iss', 'isscint.dll', 'islzma.dll', 'islzma32.exe', 'islzma64.exe')
    foreach ($bits in 32, 64) {
        $inputs += "Setup.e$bits", "SetupLdr.e$bits", "SetupCustomStyle.e$bits"
    }
    $inputs = @($inputs | Where-Object { Test-Path -LiteralPath (Join-Path $root $_) -PathType Leaf })

    # MessagesFile can specify multiple overlays. Only compiler-relative
    # resources belong here. The installer source itself is tracked by Git.
    foreach ($match in [regex]::Matches($scriptText, '(?mi)^[ \t]*Name:[^\r\n]*\bMessagesFile:[ \t]*"([^"\r\n]+)"')) {
        foreach ($entry in $match.Groups[1].Value.Split(',')) {
            $entry = $entry.Trim()
            if (-not $entry.StartsWith('compiler:', [StringComparison]::OrdinalIgnoreCase)) { continue }
            $path = [IO.Path]::GetFullPath((Join-Path $root $entry.Substring('compiler:'.Length)))
            if (-not $path.StartsWith($root, [StringComparison]::OrdinalIgnoreCase)) {
                throw 'An Inno message file points outside the selected compiler directory.'
            }
            $inputs += $path.Substring($root.Length)
        }
    }

    $records = @(foreach ($name in $inputs | Sort-Object -Unique) {
        $path = Join-Path $root $name
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "Missing Inno Setup input '$name'."
        }
        $inputHash = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
        $normalizedName = $name.Replace('\', '/').ToLowerInvariant()
        "$normalizedName=$inputHash"
        if (Test-Path -LiteralPath "$path.issig" -PathType Leaf) {
            $signatureHash = (Get-FileHash -LiteralPath "$path.issig" -Algorithm SHA256).Hash.ToLowerInvariant()
            "$normalizedName.issig=$signatureHash"
        }
    })
    $algorithm = [Security.Cryptography.SHA256]::Create()
    try {
        $bytes = [Text.Encoding]::UTF8.GetBytes(($records -join "`n"))
        return [BitConverter]::ToString($algorithm.ComputeHash($bytes)).Replace('-', '').ToLowerInvariant()
    } finally {
        $algorithm.Dispose()
    }
}

Export-ModuleMember -Function Resolve-ReleaseToolPath, ConvertFrom-ReleaseToolchainPins, Assert-ReleaseToolchainPins,
    Get-ReleaseVisualStudioEnvironment, Get-ReleaseToolVersionOutput, Resolve-ReleaseRustCompiler,
    Resolve-ReleaseCudaToolkit, Resolve-ReleaseInnoCompiler, Get-ReleaseInnoToolchain
