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
