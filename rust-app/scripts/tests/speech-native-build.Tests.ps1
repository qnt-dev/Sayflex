$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSScriptRoot '..\speech-native-build.psm1') -Force

Describe 'Whisper native diagnostic source labels' {
    $cmake = Get-Command cmake -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    It 'labels only the private native sources and leaves an existing label intact' -Skip:(-not $cmake) {
        $out = Join-Path $TestDrive 'whisper-rs-sys-abc123\out'
        $source = Join-Path $out 'whisper.cpp'
        $build = Join-Path $out 'build'
        foreach ($directory in @('ggml\src', 'examples')) {
            New-Item -ItemType Directory -Force -Path (Join-Path $source $directory) | Out-Null
        }
        New-Item -ItemType Directory -Force -Path $build | Out-Null
        $cudaSource = Join-Path $source 'ggml\src\fixture.cu'
        $example = Join-Path $source 'examples\fixture.cpp'
        $original = 'const char * name = __FILE__;'
        [IO.File]::WriteAllText($cudaSource, $original, [Text.UTF8Encoding]::new($true))
        [IO.File]::WriteAllText($example, $original)
        $driver = Join-Path $TestDrive 'apply-whisper-labels.cmake'
        @'
cmake_minimum_required(VERSION 3.17)
set(CMAKE_CURRENT_SOURCE_DIR "${fixture_source}")
set(CMAKE_BINARY_DIR "${fixture_build}")
include("${hook}")
'@ | Set-Content -LiteralPath $driver -Encoding ascii
        $hook = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\whisper-source-paths.cmake'))
        $arguments = @("-Dfixture_source=$source", "-Dfixture_build=$build", "-Dhook=$hook", '-P', $driver)
        $previousOut = $env:OUT_DIR
        try {
            $env:OUT_DIR = $out
            & $cmake.Source @arguments
            $LASTEXITCODE | Should Be 0
            $firstResult = [IO.File]::ReadAllText($cudaSource).Replace("`r`n", "`n")
            $firstResult | Should Be ('#line 1 "whisper.cpp/ggml/src/fixture.cu"' + "`n" + $original)
            [IO.File]::ReadAllBytes($cudaSource)[0] | Should Be 239
            [IO.File]::ReadAllText($example) | Should Be $original
            $timestamp = [IO.File]::GetLastWriteTimeUtc($cudaSource)
            & $cmake.Source @arguments
            $LASTEXITCODE | Should Be 0
            [IO.File]::GetLastWriteTimeUtc($cudaSource) | Should Be $timestamp
        } finally {
            $env:OUT_DIR = $previousOut
        }
    }
}

function New-SpeechBuildFixture {
    param([string]$Directory, [string]$Backend)

    $out = Join-Path $Directory 'out'
    $build = New-Item -ItemType Directory -Force -Path (Join-Path $out 'build')
    $cache = Join-Path $build.FullName 'CMakeCache.txt'
    $avx = if ($Backend -eq 'cpu-compat') { 'OFF' } else { 'ON' }
    $cuda = if ($Backend -eq 'cuda') { 'ON' } else { 'OFF' }
    $vulkan = if ($Backend -eq 'vulkan') { 'ON' } else { 'OFF' }
    $msvcCompiler = 'C:\Build Tools\VC\bin\Hostx64\x64\cl.exe'
    $cudaCompiler = 'C:\CUDA Toolkit\bin\nvcc.exe'
    $compilerDirectory = (New-Item -ItemType Directory -Force -Path (Join-Path $build.FullName 'CMakeFiles\4.4.2')).FullName
    foreach ($language in @('C', 'CXX', 'CUDA')) {
        if ($language -eq 'CUDA' -and $Backend -ne 'cuda') { continue }
        $compiler = if ($language -eq 'CUDA') { $cudaCompiler } else { $msvcCompiler }
        $compilerRecord = 'set(CMAKE_{0}_COMPILER "{1}")' -f $language, $compiler.Replace('\', '/')
        Set-Content -LiteralPath (Join-Path $compilerDirectory "CMake${language}Compiler.cmake") -Value $compilerRecord
    }
    @(
        'CMAKE_CACHE_MAJOR_VERSION:INTERNAL=4'
        'CMAKE_CACHE_MINOR_VERSION:INTERNAL=4'
        'CMAKE_CACHE_PATCH_VERSION:INTERNAL=2'
        'CMAKE_C_FLAGS_RELEASE:STRING=/MD /O2 /Ob2 /DNDEBUG /guard:cf'
        'CMAKE_CXX_FLAGS_RELEASE:STRING=/MD /O2 /Ob2 /DNDEBUG /guard:cf'
        'GGML_NATIVE:BOOL=OFF'
        'GGML_AVX512:BOOL=OFF'
        "GGML_AVX2:BOOL=$avx"
        "GGML_AVX:BOOL=$avx"
        "GGML_FMA:BOOL=$avx"
        "GGML_F16C:BOOL=$avx"
        "GGML_BMI2:BOOL=$avx"
        'GGML_SSE42:BOOL=ON'
        "GGML_CUDA:BOOL=$cuda"
        "GGML_VULKAN:BOOL=$vulkan"
        if ($Backend -eq 'cuda') {
            'GGML_STATIC:BOOL=OFF'
            'CMAKE_CUDA_ARCHITECTURES:STRING=75;86;120'
            'CMAKE_CUDA_RUNTIME_LIBRARY:STRING=Shared'
        }
        if ($Backend -eq 'vulkan') { 'CMAKE_GENERATOR:INTERNAL=Ninja' }
    ) | Set-Content -LiteralPath $cache

    $isa = if ($Backend -eq 'cpu-compat') { '/arch:SSE4.2 GGML_SSE42' }
           else { '/arch:AVX2 GGML_AVX2;GGML_FMA;GGML_F16C;__BMI2__;GGML_BMI2' }
    $log = Join-Path $Directory 'output'
    @(
        "-- Adding CPU backend variant ggml-cpu: $isa"
        if ($Backend -eq 'cuda') {
            '-- Using CMAKE_CUDA_ARCHITECTURES=75;86;120 CMAKE_CUDA_ARCHITECTURES_NATIVE=86-real'
        }
        if ($Backend -eq 'vulkan') { '-- Vulkan found' }
    ) | Set-Content -LiteralPath $log

    $record = @{
        reason = 'build-script-executed'
        package_id = 'registry+https://github.com/rust-lang/crates.io-index#whisper-rs-sys@0.15.0'
        out_dir = $out
    }
    $messages = Join-Path $Directory 'cargo.jsonl'
    $record | ConvertTo-Json -Compress | Set-Content -LiteralPath $messages
    $parameters = @{ CargoMessagesPath = $messages; Backend = $Backend; MsvcCompiler = $msvcCompiler }
    if ($Backend -eq 'cuda') {
        $parameters.CudaArchitectures = '75;86;120'
        $parameters.CudaCompiler = $cudaCompiler
    }
    [pscustomobject]@{
        Messages = $messages; Record = $record; Cache = $cache; Log = $log
        CompilerDirectory = $compilerDirectory; Parameters = $parameters
    }
}

Describe 'Speech native build evidence for the active Cargo package' {
    It 'accepts the active <backend> native build' -TestCases @(
        @{ Backend = 'cpu' }
        @{ Backend = 'cpu-compat' }
        @{ Backend = 'cuda' }
        @{ Backend = 'vulkan' }
    ) {
        param($Backend)
        $fixture = New-SpeechBuildFixture (Join-Path $TestDrive "valid-$Backend") $Backend
        $params = $fixture.Parameters
        Assert-SpeechNativeBuild @params
    }

    It 'rejects <issue> in the selected <backend> CMake cache' -TestCases @(
        @{ Issue = 'missing C++ optimization'; Backend = 'cpu'; From = 'CMAKE_CXX_FLAGS_RELEASE:STRING=/MD /O2 /Ob2 /DNDEBUG /guard:cf'; To = 'CMAKE_CXX_FLAGS_RELEASE:STRING=/MD /Ob2 /DNDEBUG /guard:cf' }
        @{ Issue = 'missing C Control Flow Guard'; Backend = 'cpu'; From = 'CMAKE_C_FLAGS_RELEASE:STRING=/MD /O2 /Ob2 /DNDEBUG /guard:cf'; To = 'CMAKE_C_FLAGS_RELEASE:STRING=/MD /O2 /Ob2 /DNDEBUG' }
        @{ Issue = 'missing C++ Control Flow Guard'; Backend = 'cpu'; From = 'CMAKE_CXX_FLAGS_RELEASE:STRING=/MD /O2 /Ob2 /DNDEBUG /guard:cf'; To = 'CMAKE_CXX_FLAGS_RELEASE:STRING=/MD /O2 /Ob2 /DNDEBUG' }
        @{ Issue = 'disabled FMA'; Backend = 'cpu'; From = 'GGML_FMA:BOOL=ON'; To = 'GGML_FMA:BOOL=OFF' }
        @{ Issue = 'unexpected AVX2'; Backend = 'cpu-compat'; From = 'GGML_AVX2:BOOL=OFF'; To = 'GGML_AVX2:BOOL=ON' }
        @{ Issue = 'missing architecture'; Backend = 'cuda'; From = 'STRING=75;86;120'; To = 'STRING=75;86' }
        @{ Issue = 'static CUDA runtime'; Backend = 'cuda'; From = 'STRING=Shared'; To = 'STRING=Static' }
        @{ Issue = 'disabled Vulkan'; Backend = 'vulkan'; From = 'GGML_VULKAN:BOOL=ON'; To = 'GGML_VULKAN:BOOL=OFF' }
        @{ Issue = 'different Vulkan generator'; Backend = 'vulkan'; From = 'INTERNAL=Ninja'; To = 'INTERNAL=Visual Studio 17 2022' }
    ) {
        param($Issue, $Backend, $From, $To)
        $fixture = New-SpeechBuildFixture (Join-Path $TestDrive $Issue) $Backend
        $cache = Get-Content -LiteralPath $fixture.Cache -Raw
        Set-Content -LiteralPath $fixture.Cache -Value ($cache.Replace($From, $To))
        $params = $fixture.Parameters
        { Assert-SpeechNativeBuild @params } | Should Throw 'CMake cache has'
    }

    It 'rejects a compatibility build whose compiler actually selected AVX2' {
        $fixture = New-SpeechBuildFixture (Join-Path $TestDrive 'wrong-isa') 'cpu-compat'
        Set-Content -LiteralPath $fixture.Log -Value '-- Adding CPU backend variant ggml-cpu: /arch:AVX2 GGML_AVX2;GGML_FMA;GGML_F16C;__BMI2__;GGML_BMI2'
        $params = $fixture.Parameters
        { Assert-SpeechNativeBuild @params } | Should Throw 'Unexpected effective CPU variant'
    }

    It 'rejects effective CUDA architectures that disagree with the expected list despite a correct cache' {
        $fixture = New-SpeechBuildFixture (Join-Path $TestDrive 'effective-cuda') 'cuda'
        $log = Get-Content -LiteralPath $fixture.Log -Raw
        Set-Content -LiteralPath $fixture.Log -Value ($log.Replace('=75;86;120 ', '=86 '))
        $params = $fixture.Parameters
        { Assert-SpeechNativeBuild @params } | Should Throw 'Unexpected effective CUDA architectures'
    }

    It 'rejects the <Language> compiler from a different installation even with a matching cache hint' -TestCases @(
        @{ Language = 'C'; Backend = 'cpu'; ExpectedKey = 'MsvcCompiler'; Executable = 'cl.exe' }
        @{ Language = 'CXX'; Backend = 'vulkan'; ExpectedKey = 'MsvcCompiler'; Executable = 'cl.exe' }
        @{ Language = 'CUDA'; Backend = 'cuda'; ExpectedKey = 'CudaCompiler'; Executable = 'nvcc.exe' }
    ) {
        param($Language, $Backend, $ExpectedKey, $Executable)
        $fixture = New-SpeechBuildFixture (Join-Path $TestDrive "wrong-compiler-$Language") $Backend
        $params = $fixture.Parameters
        $key = "CMAKE_${Language}_COMPILER"
        Add-Content -LiteralPath $fixture.Cache -Value ('{0}:FILEPATH={1}' -f $key, $params[$ExpectedKey])
        $file = Join-Path $fixture.CompilerDirectory "CMake${Language}Compiler.cmake"
        Set-Content -LiteralPath $file -Value ('set({0} "D:/other compiler/bin/{1}")' -f $key, $Executable)
        { Assert-SpeechNativeBuild @params } | Should Throw "$key actually selected"
    }

    It 'rejects missing compiler evidence even with a complete record from a different CMake version' {
        $fixture = New-SpeechBuildFixture (Join-Path $TestDrive 'missing-compiler') 'cpu'
        $params = $fixture.Parameters
        Rename-Item -LiteralPath $fixture.CompilerDirectory -NewName '4.4.1'
        { Assert-SpeechNativeBuild @params } | Should Throw 'Expected one generated compiler record directory for CMake 4.4.2'
    }

    It 'does not use a valid cache belonging to another Cargo package' {
        $fixture = New-SpeechBuildFixture (Join-Path $TestDrive 'active') 'cpu-compat'
        $unrelated = New-SpeechBuildFixture (Join-Path $TestDrive 'unrelated') 'cpu'
        $unrelated.Record.package_id = 'registry+https://github.com/rust-lang/crates.io-index#other-whisper-rs-sys@0.15.0'
        $unrelated.Record | ConvertTo-Json -Compress | Add-Content -LiteralPath $fixture.Messages
        $params = $fixture.Parameters
        $params.Backend = 'cpu'
        { Assert-SpeechNativeBuild @params } | Should Throw 'CMake cache has'
    }

    It 'rejects two different active output directories for the same package' {
        $fixture = New-SpeechBuildFixture (Join-Path $TestDrive 'first') 'cpu'
        $other = New-SpeechBuildFixture (Join-Path $TestDrive 'second') 'cpu'
        $other.Record | ConvertTo-Json -Compress | Add-Content -LiteralPath $fixture.Messages
        $params = $fixture.Parameters
        { Assert-SpeechNativeBuild @params } | Should Throw 'found 2'
    }

    It 'rejects Cargo output with no build-script-executed record for the package' {
        $fixture = New-SpeechBuildFixture (Join-Path $TestDrive 'missing-record') 'cpu'
        $fixture.Record.reason = 'compiler-artifact'
        $fixture.Record | ConvertTo-Json -Compress | Set-Content -LiteralPath $fixture.Messages
        $params = $fixture.Parameters
        { Assert-SpeechNativeBuild @params } | Should Throw 'found 0'
    }
}

Describe 'Speech validation in the publish script' {
    It 'checks the <Backend> build result and native configuration before staging its worker' -TestCases @(
        @{ Backend = 'cpu'; Build = '\$cpuTarget.*--workspace'; StagingSource = '$cpuTarget'; StagingName = '$binaryMap[$sourceName]' }
        @{ Backend = 'cpu-compat'; Build = '\$compatTarget.*--features cpu-compat'; StagingSource = '$compatTarget'; StagingName = 'SayFlex.Speech.CpuCompat.exe' }
        @{ Backend = 'cuda'; Build = '\$cudaTarget.*--features cuda'; StagingSource = '$cudaTarget'; StagingName = 'SayFlex.Speech.Cuda.exe' }
        @{ Backend = 'vulkan'; Build = '\$vulkanTarget.*--features vulkan'; StagingSource = '$vulkanTarget'; StagingName = 'SayFlex.Speech.Vulkan.exe' }
    ) {
        param($Backend, $Build, $StagingSource, $StagingName)
        $path = Join-Path $PSScriptRoot '..\publish.ps1'
        $errors = $null
        $ast = [System.Management.Automation.Language.Parser]::ParseFile($path, [ref]$null, [ref]$errors)
        $errors.Count | Should Be 0
        $commands = $ast.FindAll({param($node) $node -is [System.Management.Automation.Language.CommandAst]}, $true)
        $gate = @($commands | Where-Object {
            $_.GetCommandName() -eq 'Assert-SpeechNativeBuild' -and $_.Extent.Text -match "-Backend $Backend(?:\s|$)"
        })
        $gate.Count | Should Be 1
        $gate[0].Extent.Text | Should Match '-CargoMessagesPath \$cargoMessagesPath'
        $gate[0].Extent.Text | Should Match '-MsvcCompiler \$msvcCompiler\.FullName'
        if ($Backend -eq 'cuda') {
            $gate[0].Extent.Text | Should Match '-CudaArchitectures \$cudaArchitectures'
            $gate[0].Extent.Text | Should Match '-CudaCompiler \$nvcc'
        }

        $statement = $gate[0].Parent
        $statements = @($statement.Parent.Statements)
        $index = [array]::IndexOf($statements, $statement)
        ($index -ge 2) | Should Be $true
        $buildCommand = $statements[$index - 2].Extent.Text
        $statements[$index - 1].Extent.Text | Should Match '(?s)if\s*\(\$LASTEXITCODE -ne 0\)\s*\{\s*throw\b'
        $buildCommand | Should Match '>\s*\$cargoMessagesPath\s*$'
        if ($Backend -eq 'vulkan') {
            $buildCommand | Should Match '\$env:ComSpec\s+/d\s+/s\s+/c\s+\$vulkanBuildCommand'
            $buildCommand = $statements[$index - 3].Extent.Text
            $buildCommand | Should Match '\$vulkanBuildCommand\s*='
        }
        $buildCommand | Should Match ('(?s)' + $Build + '.*\$cargoJson\b')

        $copies = @($commands | Where-Object {
            $_.GetCommandName() -eq 'Copy-Item' -and $_.Extent.Text.Contains($StagingSource) -and $_.Extent.Text.Contains($StagingName)
        })
        $copies.Count | Should Be 1
        ($gate[0].Extent.EndOffset -lt $copies[0].Extent.StartOffset) | Should Be $true
        if ($Backend -eq 'cpu') {
            $ast.Extent.Text | Should Match "'sayflex-speech-worker\.exe'\s*=\s*'SayFlex\.Speech\.Cpu\.exe'"
        }
    }
}
