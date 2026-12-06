$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSScriptRoot '..\release-toolchain.psm1') -Force

Describe 'Release toolchain selection' {
    BeforeEach {
        $defaultTool = Join-Path $TestDrive 'default-cmake.exe'
        $pinnedTool = Join-Path $TestDrive 'pinned-cmake.exe'
        Set-Content -LiteralPath $defaultTool -Value 'default'
        Set-Content -LiteralPath $pinnedTool -Value 'pinned'
    }

    It 'prefers the requested executable over the default' {
        Resolve-ReleaseToolPath CMake $pinnedTool @($defaultTool) | Should Be $pinnedTool
    }

    It 'fails when an explicit path is unavailable even if a default is installed' {
        $missing = Join-Path $TestDrive 'missing-cmake.exe'
        { Resolve-ReleaseToolPath CMake $missing @($defaultTool) } | Should Throw 'explicit CMake path'
    }

    It 'uses the existing default discovery when no path was requested' {
        Resolve-ReleaseToolPath CMake '' @($defaultTool) | Should Be $defaultTool
    }

    It 'rejects an incomplete explicitly selected SDK before falling back' {
        $defaultSdk = New-Item -ItemType Directory -Force -Path (Join-Path $TestDrive 'sdk-default')
        $pinnedSdk = New-Item -ItemType Directory -Force -Path (Join-Path $TestDrive 'sdk-pinned')
        Set-Content -LiteralPath (Join-Path $defaultSdk.FullName 'compiler.exe') -Value 'default'
        {
            Resolve-ReleaseToolPath SDK $pinnedSdk.FullName @($defaultSdk.FullName) @('compiler.exe')
        } | Should Throw 'explicit SDK path'
    }

    It 'records actual Inno executable and engine hashes without inventing a version' {
        $compiler = Join-Path $TestDrive 'ISCC.exe'
        $engine = Join-Path $TestDrive 'ISCmplr.dll'
        Set-Content -LiteralPath $compiler -Value 'compiler fixture'
        Set-Content -LiteralPath $engine -Value 'engine fixture'
        $actual = Get-ReleaseInnoToolchain $compiler
        $actual.inno_setup | Should BeNullOrEmpty
        $actual.inno_setup_sha256 | Should Be (Get-FileHash -LiteralPath $compiler).Hash.ToLowerInvariant()
        $actual.inno_setup_engine_sha256 | Should Be (Get-FileHash -LiteralPath $engine).Hash.ToLowerInvariant()
        $pins = ConvertFrom-ReleaseToolchainPins ('{"inno_setup_engine_sha256":"' + $actual.inno_setup_engine_sha256 + '"}')
        Assert-ReleaseToolchainPins $pins $actual
    }

    It 'detects Inno language or setup input drift when the compiler and engine are unchanged' {
        $inno = Join-Path $TestDrive 'compiler-inputs'
        New-Item -ItemType Directory -Force -Path (Join-Path $inno 'Languages') | Out-Null
        $compiler = Join-Path $inno 'ISCC.exe'
        $source = Join-Path $TestDrive 'fixture.iss'
        foreach ($name in @('ISCC.exe', 'ISCmplr.dll', 'ISPP.dll', 'SetupLdr.e64', 'Default.isl', 'Languages\Russian.isl')) {
            Set-Content -LiteralPath (Join-Path $inno $name) -Value $name -Encoding ascii
        }
        @(
            '  ; Name: "ignored"; MessagesFile: "compiler:ignored.isl"'
            'Name: "russian"; MessagesFile: "compiler:Default.isl,compiler:Languages\Russian.isl"'
        ) | Set-Content -LiteralPath $source -Encoding ascii

        $baseline = Get-ReleaseInnoToolchain $compiler $source
        $baseline.inno_setup_inputs_sha256 | Should Match '^[0-9a-f]{64}$'
        foreach ($name in @('Languages\Russian.isl', 'SetupLdr.e64')) {
            $path = Join-Path $inno $name
            Set-Content -LiteralPath $path -Value 'changed' -Encoding ascii
            $changed = Get-ReleaseInnoToolchain $compiler $source
            $changed.inno_setup_sha256 | Should Be $baseline.inno_setup_sha256
            $changed.inno_setup_engine_sha256 | Should Be $baseline.inno_setup_engine_sha256
            { Assert-ReleaseToolchainPins $baseline $changed } | Should Throw 'inno_setup_inputs_sha256'
            Set-Content -LiteralPath $path -Value $name -Encoding ascii
        }
        $restored = Get-ReleaseInnoToolchain $compiler $source
        Assert-ReleaseToolchainPins $baseline $restored
        $pin = ConvertFrom-ReleaseToolchainPins ('{"inno_setup_inputs_sha256":"' + $restored.inno_setup_inputs_sha256 + '"}')
        Assert-ReleaseToolchainPins $pin $restored
    }
}

Describe 'Release CUDA Toolkit identity' {
    BeforeEach {
        $base = Join-Path $TestDrive ([Guid]::NewGuid().ToString('N'))
        $defaultRoot = Join-Path $base 'installed'
        $defaultToolkit = Join-Path $defaultRoot 'v13.0'
        $customToolkit = Join-Path $base 'toolkit outside Program Files'
        $runtimeNames = 'cublas64_13.dll', 'cublasLt64_13.dll', 'cudart64_13.dll'
        foreach ($toolkit in $defaultToolkit, $customToolkit) {
            $runtime = Join-Path $toolkit 'bin\x64'
            New-Item -ItemType Directory -Path $runtime -Force | Out-Null
            Set-Content -LiteralPath (Join-Path $toolkit 'bin\nvcc.exe') -Value 'not executed'
            foreach ($name in $runtimeNames) {
                Set-Content -LiteralPath (Join-Path $runtime $name) -Value 'not loaded'
            }
        }
    }

    It 'uses the configured SDK for the compiler and identity runtime even when a default exists' {
        $toolkit = Resolve-ReleaseCudaToolkit -ExplicitPath $customToolkit -DefaultRoot $defaultRoot -RequireCompiler
        $toolkit.Root | Should Be $customToolkit
        $toolkit.CompilerPath | Should Be (Join-Path $customToolkit 'bin\nvcc.exe')
        $toolkit.RuntimeDirectory | Should Be (Join-Path $customToolkit 'bin\x64')
    }

    It 'rejects incomplete explicitly selected SDKs without replacing them with the default' {
        $runtimeFile = Join-Path $customToolkit 'bin\x64\cudart64_13.dll'
        Remove-Item -LiteralPath $runtimeFile
        { Resolve-ReleaseCudaToolkit -ExplicitPath $customToolkit -DefaultRoot $defaultRoot } |
            Should Throw 'explicit CUDA Toolkit'
        Set-Content -LiteralPath $runtimeFile -Value 'not loaded'
        Remove-Item -LiteralPath (Join-Path $customToolkit 'bin\nvcc.exe')
        { Resolve-ReleaseCudaToolkit -ExplicitPath $customToolkit -DefaultRoot $defaultRoot } |
            Should Throw 'explicit CUDA Toolkit'
    }

    It 'keeps default runtime discovery available for standalone validation' {
        Remove-Item -LiteralPath (Join-Path $defaultToolkit 'bin\nvcc.exe')
        $runtime = Resolve-ReleaseCudaToolkit -ExplicitPath '' -DefaultRoot $defaultRoot
        $runtime.RuntimeDirectory | Should Be (Join-Path $defaultToolkit 'bin\x64')
        { Resolve-ReleaseCudaToolkit -ExplicitPath '' -DefaultRoot $defaultRoot -RequireCompiler } |
            Should Throw 'A CUDA 13 Toolkit'
    }

    It 'binds fresh installer staging and both validators to the selected toolkit' {
        $scripts = Split-Path -Parent $PSScriptRoot
        $package = Get-Content -LiteralPath (Join-Path $scripts 'build-installer.ps1') -Raw
        $publish = Get-Content -LiteralPath (Join-Path $scripts 'publish.ps1') -Raw
        $validate = Get-Content -LiteralPath (Join-Path $scripts 'validate-release.ps1') -Raw

        ([regex]::Matches($package, '-CudaToolkitRoot \$cudaToolkitRoot')).Count | Should Be 3
        $publish | Should Match '-CudaToolkitRoot \$cudaRoot'
        $validate | Should Match 'Resolve-ReleaseCudaToolkit -ExplicitPath \$CudaToolkitRoot'
    }
}

Describe 'Release Rust compiler identity' {
    It 'resolves a bare RUSTC, a workspace-relative Cargo override, and the default sibling' {
        $workspace = (New-Item -ItemType Directory -Path (Join-Path $TestDrive 'rust-workspace')).FullName
        $toolchain = (New-Item -ItemType Directory -Path (Join-Path $TestDrive 'rust-toolchain')).FullName
        $cargo = Join-Path $toolchain 'cargo.exe'
        $sibling = Join-Path $toolchain 'rustc.exe'
        $bareName = 'sayflex-probe-rustc.exe'
        $bare = Join-Path $TestDrive $bareName
        $relative = Join-Path $workspace 'relative-rustc.exe'
        foreach ($fixture in @($cargo, $sibling, $bare, $relative)) {
            Set-Content -LiteralPath $fixture -Value 'not executed'
        }

        $previousRustc = $env:RUSTC
        $previousCargoRustc = $env:CARGO_BUILD_RUSTC
        $previousPath = $env:PATH
        $caller = (Get-Location).Path
        try {
            $env:PATH = "$TestDrive;$previousPath"
            $env:RUSTC = $bareName
            $env:CARGO_BUILD_RUSTC = '.\relative-rustc.exe'
            Resolve-ReleaseRustCompiler $cargo $workspace | Should Be $bare

            $env:RUSTC = 'missing-sayflex-probe-rustc.exe'
            { Resolve-ReleaseRustCompiler $cargo $workspace } | Should Throw 'explicit rustc command was not found'
            $env:RUSTC = $null
            Resolve-ReleaseRustCompiler $cargo $workspace | Should Be $relative

            $env:CARGO_BUILD_RUSTC = $null
            Resolve-ReleaseRustCompiler $cargo $workspace | Should Be $sibling
            (Get-Location).Path | Should Be $caller
        } finally {
            $env:RUSTC = $previousRustc
            $env:CARGO_BUILD_RUSTC = $previousCargoRustc
            $env:PATH = $previousPath
        }
    }

    It 'binds the probed compiler to the Cargo build environment' {
        $publisher = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\publish.ps1') -Raw
        $publisher | Should Match '(?s)\$rustc = Resolve-ReleaseRustCompiler -CargoPath \$cargoPath -Workspace \$rustRoot.*?rustc = Get-ReleaseToolVersionOutput \$rustc.*?\$vsEnvironment\.RUSTC = \$rustc.*?& \$cargoPath build'
    }
}

Describe 'Exact release toolchain version pins' {
    It 'accepts a matching subset and an empty unpinned configuration' {
        $actual = [ordered]@{ cmake = '3.32.0'; msvc = '14.42.34436' }
        Assert-ReleaseToolchainPins (ConvertFrom-ReleaseToolchainPins '{"cmake":"3.32.0"}') $actual
        Assert-ReleaseToolchainPins (ConvertFrom-ReleaseToolchainPins '') $actual
    }

    It 'reports expected and actual versions when the selected tool differs' {
        $pins = ConvertFrom-ReleaseToolchainPins '{"cmake":"3.32.0"}'
        { Assert-ReleaseToolchainPins $pins @{ cmake = '3.32.1' } } |
            Should Throw "cmake is '3.32.1', expected '3.32.0'"
    }

    It 'rejects a pin whose version is missing from the recorded toolchain' {
        $pins = ConvertFrom-ReleaseToolchainPins '{"inno_setup":"6.4.0"}'
        { Assert-ReleaseToolchainPins $pins @{ cmake = '3.32.0' } } |
            Should Throw 'inno_setup is unavailable'
    }

    It 'rejects misspelled keys and non-string pins' {
        { ConvertFrom-ReleaseToolchainPins '{"cmkae":"3.32.0"}' } | Should Throw 'Unknown toolchain key'
        { ConvertFrom-ReleaseToolchainPins '{"cmake":3}' } | Should Throw 'non-empty string'
        { ConvertFrom-ReleaseToolchainPins '[{"cmake":"3.32.0"}]' } | Should Throw 'JSON object'
    }
}
