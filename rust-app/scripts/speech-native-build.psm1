Set-StrictMode -Version Latest

function Get-SpeechNativeReleaseCompilerFlags {
    '/MD /O2 /Ob2 /DNDEBUG /guard:cf'
}

function Get-WhisperBuildOutput {
    param([string]$CargoMessagesPath)

    # More than one whisper-rs-sys fingerprint can coexist in one target directory.
    # Cargo reports the selected build script's out_dir even for a fresh artifact.
    $reader = [IO.File]::OpenText($CargoMessagesPath)
    $directories = @(try {
        while ($null -ne ($line = $reader.ReadLine())) {
            if ($line -notmatch '"reason"\s*:\s*"build-script-executed"') { continue }
            $event = ConvertFrom-Json -InputObject $line -ErrorAction Stop
            if ($event.package_id -notmatch '#whisper-rs-sys@[^#\s]+$') { continue }
            if (-not [IO.Path]::IsPathRooted($event.out_dir)) {
                throw "Missing absolute whisper-rs-sys out_dir in '$CargoMessagesPath'."
            }
            [IO.Path]::GetFullPath($event.out_dir)
        }
    } finally { $reader.Dispose() })
    $distinct = @($directories | Sort-Object -Unique)
    if ($distinct.Count -ne 1) {
        throw "Expected one active whisper-rs-sys out_dir in '$CargoMessagesPath', found $($distinct.Count)."
    }
    $distinct[0]
}

function Get-SortedCudaArchitectures([string]$Architectures) {
    ($Architectures -split ';' | Sort-Object) -join ';'
}

function Assert-SpeechNativeCompiler {
    param([string]$Directory, [string]$Language, [string]$Expected, [string]$Origin, [string]$Retry)

    $fileName = "CMake${Language}Compiler.cmake"
    $file = Join-Path $Directory $fileName
    if (-not [IO.File]::Exists($file)) { throw "$Origin. Missing generated compiler record '$fileName'. $Retry" }

    $key = "CMAKE_${Language}_COMPILER"
    $declaration = '^\s*set\(' + $key + '\s+"([^"\r\n]+)"\s*\)\s*$'
    $paths = @(foreach ($line in [IO.File]::ReadLines($file)) {
        if ($line -cmatch $declaration) { $Matches[1] }
    })
    if ($paths.Count -ne 1 -or $paths[0] -notmatch '^(?:[A-Za-z]:[\\/]|[\\/]{2})') {
        throw "$Origin. '$fileName' does not identify one absolute $key path. $Retry"
    }
    $resolved = [IO.Path]::GetFullPath($paths[0])
    $expectedPath = [IO.Path]::GetFullPath($Expected)
    if (-not $resolved.Equals($expectedPath, [StringComparison]::OrdinalIgnoreCase)) {
        throw "$Origin. $key actually selected '$resolved', expected '$expectedPath'. $Retry"
    }
}

function Assert-SpeechNativeBuild {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][string]$CargoMessagesPath,
        [Parameter(Mandatory)][ValidateSet('cpu', 'cpu-compat', 'cuda', 'vulkan')][string]$Backend,
        [Parameter(Mandatory)][string]$MsvcCompiler,
        [string]$CudaArchitectures,
        [string]$CudaCompiler
    )

    $outDir = Get-WhisperBuildOutput $CargoMessagesPath
    $cachePath = Join-Path $outDir 'build\CMakeCache.txt'
    $outputPath = Join-Path (Split-Path -Parent $outDir) 'output'
    $origin = "Cannot stage $Backend speech worker from '$outDir'"
    $retry = 'Retry with a clean build target for this backend.'
    foreach ($file in @($cachePath, $outputPath)) {
        if (-not [IO.File]::Exists($file)) { throw "$origin. Missing '$file'. $retry" }
    }

    $avx = if ($Backend -eq 'cpu-compat') { 'OFF' } else { 'ON' }
    $releaseCompilerFlags = Get-SpeechNativeReleaseCompilerFlags
    $expected = [ordered]@{
        GGML_NATIVE = 'OFF'; GGML_AVX512 = 'OFF'; GGML_SSE42 = 'ON'
        GGML_AVX = $avx; GGML_AVX2 = $avx; GGML_FMA = $avx; GGML_F16C = $avx; GGML_BMI2 = $avx
        GGML_CUDA = 'OFF'; GGML_VULKAN = 'OFF'
        CMAKE_C_FLAGS_RELEASE = $releaseCompilerFlags
        CMAKE_CXX_FLAGS_RELEASE = $releaseCompilerFlags
    }
    if ($Backend -eq 'cuda') {
        if ([string]::IsNullOrWhiteSpace($CudaArchitectures)) { throw "$origin. Missing expected CUDA architectures." }
        if ([string]::IsNullOrWhiteSpace($CudaCompiler)) { throw "$origin. Missing expected CUDA compiler." }
        $expected.GGML_CUDA = 'ON'
        $expected.GGML_STATIC = 'OFF'
        $expected.CMAKE_CUDA_RUNTIME_LIBRARY = 'Shared'
        $expected.CMAKE_CUDA_ARCHITECTURES = Get-SortedCudaArchitectures $CudaArchitectures
    } elseif ($Backend -eq 'vulkan') {
        $expected.GGML_VULKAN = 'ON'
        $expected.CMAKE_GENERATOR = 'Ninja'
    }

    $actual = @{}
    foreach ($line in [IO.File]::ReadAllLines($cachePath)) {
        if ($line -match '^([A-Za-z_]\w*):[^=]+=(.*)$') { $actual[$Matches[1]] = $Matches[2] }
    }
    if ($Backend -eq 'cuda') {
        $actual['CMAKE_CUDA_ARCHITECTURES'] = Get-SortedCudaArchitectures $actual['CMAKE_CUDA_ARCHITECTURES']
    }
    foreach ($key in $expected.Keys) {
        if ($actual[$key] -cne $expected[$key]) {
            throw "$origin. CMake cache has $key='$($actual[$key])', expected '$($expected[$key])'. $retry"
        }
    }

    # Visual Studio can omit compiler paths from CMakeCache.txt. The generated
    # files record the compiler CMake identified for each language.
    $cmakeVersion = @('MAJOR', 'MINOR', 'PATCH' | ForEach-Object {
        [string]$actual["CMAKE_CACHE_${_}_VERSION"]
    }) -join '.'
    if ($cmakeVersion -notmatch '^\d+\.\d+\.\d+$') {
        throw "$origin. CMake cache does not identify the compiler record version. $retry"
    }
    $metadataRoot = Join-Path ([IO.Path]::GetDirectoryName($cachePath)) 'CMakeFiles'
    $versionPattern = '^' + [regex]::Escape($cmakeVersion) + '(?:-[A-Za-z0-9._-]+)?$'
    $compilerDirectories = @(Get-ChildItem -LiteralPath $metadataRoot -Directory -ErrorAction SilentlyContinue |
        Where-Object Name -Match $versionPattern)
    if ($compilerDirectories.Count -ne 1) {
        throw "$origin. Expected one generated compiler record directory for CMake $cmakeVersion. $retry"
    }
    $compilerDirectory = $compilerDirectories[0].FullName
    Assert-SpeechNativeCompiler $compilerDirectory C $MsvcCompiler $origin $retry
    Assert-SpeechNativeCompiler $compilerDirectory CXX $MsvcCompiler $origin $retry
    if ($Backend -eq 'cuda') {
        Assert-SpeechNativeCompiler $compilerDirectory CUDA $CudaCompiler $origin $retry
    }

    # The pinned GGML CMake project prints the effective MSVC flags and definitions,
    # and CUDA's resolved architectures (which CMake can change after reading the cache).
    $expectedIsa = if ($Backend -eq 'cpu-compat') { '/arch:SSE4.2 GGML_SSE42' }
        else { '/arch:AVX2 GGML_AVX2;GGML_FMA;GGML_F16C;__BMI2__;GGML_BMI2' }
    $sawIsa = $false
    $sawGpu = $Backend -notin @('cuda', 'vulkan')
    $reader = [IO.File]::OpenText($outputPath)
    try {
        while ($null -ne ($line = $reader.ReadLine())) {
            if ($line -match '^-- Adding CPU backend variant ([^:]+):\s*(.*)$') {
                if ($Matches[1] -cne 'ggml-cpu' -or $Matches[2].Trim() -cne $expectedIsa) {
                    throw "$origin. Unexpected effective CPU variant in '$line'. Expected '$expectedIsa'. $retry"
                }
                $sawIsa = $true
            } elseif ($Backend -eq 'cuda' -and $line -match '^-- Using CMAKE_CUDA_ARCHITECTURES=(\S+)\s') {
                if ((Get-SortedCudaArchitectures $Matches[1]) -cne $expected.CMAKE_CUDA_ARCHITECTURES) {
                    throw "$origin. Unexpected effective CUDA architectures in '$line'. Expected '$CudaArchitectures'. $retry"
                }
                $sawGpu = $true
            } elseif ($Backend -eq 'vulkan' -and $line.TrimEnd() -ceq '-- Vulkan found') {
                $sawGpu = $true
            } elseif ($line -match '^-- Build files have been written to: (.+)$' -and
                [IO.Path]::GetFullPath($Matches[1]) -eq [IO.Path]::GetDirectoryName($cachePath)) {
                break
            }
        }
    } finally { $reader.Dispose() }
    if (-not $sawIsa -or -not $sawGpu) {
        throw "$origin. The effective $Backend configuration is missing from '$outputPath'. $retry"
    }
}

Export-ModuleMember -Function Assert-SpeechNativeBuild, Get-SpeechNativeReleaseCompilerFlags
