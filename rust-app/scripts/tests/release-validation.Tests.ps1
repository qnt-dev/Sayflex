$ErrorActionPreference = 'Stop'

$module = Join-Path $PSScriptRoot '..\release-validation.psm1'
Import-Module $module -Force

Describe 'SayFlex release staging lock' {
    It 'keeps other processes out after nested publish releases its own claim' {
        $name = 'Local\SayFlex.PackageCheck.' + [Guid]::NewGuid().ToString('N')
        $outer = Enter-SayFlexPublishLock -MutexName $name
        $contender = $null
        try {
            $inner = Enter-SayFlexPublishLock -MutexName $name
            $inner.ReleaseMutex()
            $inner.Dispose()
            $contender = Start-Job -ScriptBlock {
                param($modulePath, $mutexName)
                $ErrorActionPreference = 'Stop'
                Import-Module $modulePath -Force
                try {
                    $unexpected = Enter-SayFlexPublishLock -MutexName $mutexName
                    $unexpected.ReleaseMutex()
                    $unexpected.Dispose()
                    'acquired'
                } catch {
                    if ($_.Exception.Message -notlike '*owns the release staging directory*') { throw }
                    'blocked'
                }
            } -ArgumentList $module, $name
            $null = Wait-Job -Job $contender -Timeout 10
            $contender.State | Should Be 'Completed'
            (Receive-Job -Job $contender) | Should Be 'blocked'
        } finally {
            if ($contender) { Remove-Job -Job $contender -Force }
            $outer.ReleaseMutex()
            $outer.Dispose()
        }
        $next = Enter-SayFlexPublishLock -MutexName $name
        $next.ReleaseMutex()
        $next.Dispose()
    }
}

Describe 'SayFlex staged binary build paths' {
    It 'reports only categories and payload paths for mixed separators and encodings' {
        $app = Join-Path $TestDrive 'build-path-scan'
        New-Item -ItemType Directory -Path (Join-Path $app 'runtime') -Force | Out-Null
        $buildName = "Developer $([char]0x00e9)"
        $knownRoot = "R:\Build\$buildName"
        $utf8 = [Text.Encoding]::UTF8.GetBytes("r:/build\$buildName/crate.rs`0")
        $wideProfile = [Text.Encoding]::Unicode.GetBytes("T:/Users\Example/project\main.rs`0")
        $wideNative = [Text.Encoding]::BigEndianUnicode.GetBytes("U:\source/whisper.cpp\ggml/src\ggml-cuda.cu`0")
        [IO.File]::WriteAllBytes((Join-Path $app 'desktop.exe'), [byte[]]([byte[]]::new(131071) + $utf8))
        [IO.File]::WriteAllBytes((Join-Path $app 'runtime/worker.dll'), [byte[]](@(1) + $wideProfile + @(2) + $wideNative))
        $clean = [Text.Encoding]::UTF8.GetBytes(
            "R:\Build\${buildName}-other\crate.rs`0/cargo/whisper.cpp/src/whisper.cpp`0" +
            "https://example.invalid/whisper.cpp/src/whisper.cpp`0" +
            "T:/Users/Example/Desktop/README.md`0U:/ggml/src/ggml.c`0"
        )
        [IO.File]::WriteAllBytes((Join-Path $app 'clean.exe'), $clean)
        [IO.File]::WriteAllBytes((Join-Path $app 'ignored.txt'), $utf8)

        $matches = @(Get-SayFlexBuildPathFailures -AppDirectory $app -BuildRoots @($knownRoot))
        $matches.Count | Should Be 3
        ($matches -contains 'build-root: desktop.exe') | Should Be $true
        ($matches -contains 'user-profile-source: runtime/worker.dll') | Should Be $true
        ($matches -contains 'whisper-native-source: runtime/worker.dll') | Should Be $true

        $genericMatches = @(Get-SayFlexBuildPathFailures -AppDirectory $app)
        $genericMatches.Count | Should Be 2
        ($genericMatches -contains 'user-profile-source: runtime/worker.dll') | Should Be $true
        ($genericMatches -contains 'whisper-native-source: runtime/worker.dll') | Should Be $true
    }

    It 'reports an unavailable payload without echoing its filesystem path' {
        $missing = Join-Path $TestDrive 'missing-build-path-scan'
        Get-SayFlexBuildPathFailures -AppDirectory $missing | Should Be 'binary-scan-unavailable: .'
    }
}

Describe 'SayFlex public release source' {
    BeforeEach {
        $fixture = Join-Path $TestDrive ([Guid]::NewGuid().ToString('N'))
        $repository = Join-Path $fixture 'checkout'
        $origin = Join-Path $fixture 'origin.git'
        New-Item -ItemType Directory -Path $repository -Force | Out-Null
        & git -C $repository init --quiet
        $identity = @('-c', 'user.name=PackagingTest', '-c', 'user.email=test@example.invalid')
        & git -C $repository @identity commit --quiet --allow-empty --no-gpg-sign -m baseline
        $baseline = (& git -C $repository rev-parse HEAD).Trim()
        & git -C $repository @identity commit --quiet --allow-empty --no-gpg-sign -m release
        $commit = (& git -C $repository rev-parse HEAD).Trim()
        & git clone --quiet --bare $repository $origin
        & git -C $repository remote add origin $origin
        $version = '0.8.13'
        $tag = "v$version"
    }

    It 'accepts the exact version when origin has a matching lightweight tag' {
        & git -C $repository tag --no-sign $tag $commit
        & git -C $origin tag --no-sign $tag $commit

        Assert-SayFlexPublicReleaseSource -RepositoryPath $repository -Version $version
    }

    It 'compares the peeled commit when origin has an annotated tag' {
        & git -C $repository @identity tag --no-sign -a $tag -m local $commit
        & git -C $origin @identity tag --no-sign -a $tag -m origin $commit

        Assert-SayFlexPublicReleaseSource -RepositoryPath $repository -Version $version
    }

    It 'rejects a local tag when origin has only a branch reaching the commit' {
        & git -C $repository tag --no-sign $tag $commit

        { Assert-SayFlexPublicReleaseSource -RepositoryPath $repository -Version $version } | Should Throw 'Origin did not confirm'
    }

    It 'rejects an origin tag that names a different commit' {
        & git -C $repository tag --no-sign $tag $commit
        & git -C $origin @identity tag --no-sign -a $tag -m origin $baseline

        { Assert-SayFlexPublicReleaseSource -RepositoryPath $repository -Version $version } | Should Throw 'does not point to the source commit'
    }

    It 'requires the expected local version tag to point to HEAD' {
        & git -C $repository tag --no-sign $tag $baseline
        & git -C $origin tag --no-sign $tag $commit

        { Assert-SayFlexPublicReleaseSource -RepositoryPath $repository -Version $version } | Should Throw 'must point to HEAD'
    }

    It 'rejects reuse and test channel packaging in public mode before tool discovery' {
        $installer = Join-Path $PSScriptRoot '..\build-installer.ps1'
        $publish = Join-Path $PSScriptRoot '..\publish.ps1'

        { & $installer -PublicRelease -SkipPublish } | Should Throw 'Public release packaging requires fresh staging'
        { & $installer -PublicRelease -TestNvidia } | Should Throw 'cannot use public-release'
        { & $publish -PublicRelease -TestNvidia } | Should Throw 'cannot use public-release'
    }
}

Describe 'SayFlex public repository presentation' {
    It 'presents the current product instead of the retired Keyboop release' {
        $repositoryReadme = Join-Path $PSScriptRoot '..\..\..\README.md'
        $content = Get-Content -LiteralPath $repositoryReadme -Raw

        $content | Should Match '(?m)^# SayFlex$'
        $content | Should Not Match '(?m)^# Keyboop for Windows$'
        $content | Should Match 'rust-app'
    }

    It 'preserves legacy copyright while naming the current SayFlex contributors' {
        $license = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\..\..\LICENSE') -Raw

        $license | Should Match '(?m)^MIT License\r?$'
        $license | Should Match '(?m)^Copyright \(c\) 2026 Keyboop for Windows contributors\r?$'
        $license | Should Match '(?m)^Copyright \(c\) 2026 SayFlex contributors\r?$'
    }

    It 'keeps the workspace version aligned with the installer, README and changelog' {
        $rustRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
        $repositoryReadme = Get-Content -LiteralPath (Join-Path $rustRoot '..\README.md') -Raw
        $workspace = Get-Content -LiteralPath (Join-Path $rustRoot 'Cargo.toml') -Raw
        $installer = Get-Content -LiteralPath (Join-Path $rustRoot 'installer\SayFlex.iss') -Raw
        $changelog = Get-Content -LiteralPath (Join-Path $rustRoot '..\CHANGELOG.md') -Raw

        $version = [regex]::Match($workspace, '(?m)^version = "([0-9]+\.[0-9]+\.[0-9]+)"\r?$')
        $version.Success | Should Be $true
        $escapedVersion = [regex]::Escape($version.Groups[1].Value)
        $installer | Should Match ('(?m)^\s*#define AppVersion "{0}"\r?$' -f $escapedVersion)
        $repositoryReadme | Should Match ('version \*\*{0}\*\*' -f $escapedVersion)
        $repositoryReadme | Should Match '\]\(CHANGELOG\.md\)'
        $firstRelease = [regex]::Match($changelog, '(?m)^## .*$').Value.TrimEnd()
        $firstRelease | Should Match ('^## {0}(?:\s|$)' -f $escapedVersion)
    }

    It 'documents the screen capture glossary and local OCR privacy boundaries' {
        $rustRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
        $readme = Get-Content -LiteralPath (Join-Path $rustRoot 'README.md') -Raw
        $security = Get-Content -LiteralPath (Join-Path $rustRoot 'SECURITY.md') -Raw
        $architecture = Get-Content -LiteralPath (
            Join-Path $rustRoot 'docs\TRANSLATION_ARCHITECTURE.md'
        ) -Raw

        $readme | Should Match 'Ctrl \+ Alt \+ G'
        $readme | Should Match '24 hours'
        $security | Should Match 'selected crop'
        $security | Should Match '500 MB'
        $security | Should Match 'personal glossary'
        $architecture | Should Match 'block_id'
        $architecture | Should Match '(?s)compact.*limited'
    }

    It 'drives the OCR benchmark through the shipped worker protocol' {
        $benchmark = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\benchmark-ocr.ps1') -Raw

        $benchmark | Should Match 'SayFlex\.Ocr\.exe'
        $benchmark | Should Match '--ocr-worker'
        $benchmark | Should Match '--ocr-bundle'
        $benchmark | Should Match 'Shipped PP-OCR worker path verified'
    }

    It 'keeps every repository-relative README link resolvable' {
        $repositoryRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..\..'))
        $repositoryReadme = Join-Path $repositoryRoot 'README.md'
        $content = Get-Content -LiteralPath $repositoryReadme -Raw
        $missing = @(
            [regex]::Matches($content, '\[[^\]]+\]\((?!https?://|#)([^)]+)\)') |
                ForEach-Object {
                    $relativePath = $_.Groups[1].Value.Split('#')[0]
                    if (-not (Test-Path -LiteralPath (Join-Path $repositoryRoot $relativePath))) {
                        $relativePath
                    }
                }
        )

        $missing | Should BeNullOrEmpty
    }

    It 'documents only released recording visualizer preview arguments' {
        $readme = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\..\README.md') -Raw

        $readme | Should Not Match '--indicator-preview=(orb|spectrum|ribbon)\b'
        foreach ($style in @('mic', 'circle', 'flow-sphere', 'pulse-matrix', 'writing-slate')) {
            $readme | Should Match "--indicator-preview=$([regex]::Escape($style))\b"
        }
    }

    It 'describes only translation providers that the current router can use' {
        $security = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\..\SECURITY.md') -Raw

        $security | Should Match 'DeepL'
        $security | Should Match 'Azure Translator'
        $security | Should Not Match 'Google Cloud Translation'
        $security | Should Match 'Every cloud row in the three lists starts switched off'
    }

    It 'resolves the notice output after Windows PowerShell initializes PSScriptRoot' {
        $generator = Get-Content -LiteralPath (
            Join-Path $PSScriptRoot '..\generate-third-party-notices.ps1'
        ) -Raw

        $generator | Should Not Match '\$OutputPath\s*=\s*\(Join-Path\s+\$PSScriptRoot'
        $generator | Should Match "if \(\[string\]::IsNullOrWhiteSpace\(\`$OutputPath\)\)"
        $generator | Should Match '\$OutputPath\s*=\s*Join-Path\s+\$rustRoot'
    }

    It 'generates identical UTF-8 notices in Windows PowerShell and PowerShell 7' {
        $generator = Join-Path $PSScriptRoot '..\generate-third-party-notices.ps1'
        $windowsPowerShellOutput = Join-Path $TestDrive 'notices-windows-powershell.md'
        $powerShellOutput = Join-Path $TestDrive 'notices-powershell.md'

        # Cargo reports downloads on stderr. Under 'Stop', Windows PowerShell turns
        # a redirected stderr line into an error; the exit code is what counts.
        & {
            $ErrorActionPreference = 'Continue'
            & powershell.exe -NoProfile -ExecutionPolicy Bypass -File $generator `
                -OutputPath $windowsPowerShellOutput *> $null
        }
        $LASTEXITCODE | Should Be 0

        & {
            $ErrorActionPreference = 'Continue'
            & pwsh.exe -NoProfile -File $generator -OutputPath $powerShellOutput *> $null
        }
        $LASTEXITCODE | Should Be 0

        (Get-FileHash -LiteralPath $windowsPowerShellOutput -Algorithm SHA256).Hash |
            Should Be (Get-FileHash -LiteralPath $powerShellOutput -Algorithm SHA256).Hash
        $content = Get-Content -LiteralPath $windowsPowerShellOutput -Raw -Encoding utf8
        $copyrightNotice = "Copyright $([char]0x00A9) SixtyFPS"
        $mojibakeNotice = "Copyright $([char]0x00C2)$([char]0x00A9) SixtyFPS"
        $content | Should Match ([regex]::Escape($copyrightNotice))
        $content | Should Not Match ([regex]::Escape($mojibakeNotice))
    }

    It 'ships no NVIDIA runtime and discloses the in-app NVIDIA download' {
        $publish = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\publish.ps1') -Raw
        $generator = Get-Content -LiteralPath (
            Join-Path $PSScriptRoot '..\generate-third-party-notices.ps1'
        ) -Raw
        $validator = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\validate-release.ps1') -Raw

        $publish | Should Not Match 'Copy-Item[^\r\n]*cublas'
        $publish | Should Match "runtime_bundled = \`$false"
        $generator | Should Match 'cudart64_13\.dll'
        $generator | Should Match 'contains no NVIDIA files'
        $validator | Should Match 'Assert-NoBundledNvidiaRuntime'
    }

    It 'ships and validates the OCR worker in the ordinary release payload' {
        $publish = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\publish.ps1') -Raw
        $validator = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\validate-release.ps1') -Raw
        $generator = Get-Content -LiteralPath (
            Join-Path $PSScriptRoot '..\generate-third-party-notices.ps1'
        ) -Raw
        $notice = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\..\THIRD_PARTY_NOTICES.md') -Raw

        $publish | Should Match "'sayflex-ocr-worker\.exe'\s*=\s*'SayFlex\.Ocr\.exe'"
        $publish | Should Match "SayFlex\.Ocr\.exe'\)[\s``]+-ArgumentList '--install-models'"
        $validator | Should Match "'SayFlex\.Ocr\.exe'"
        $validator | Should Match "ocr-models\\screen-ocr-ppocrv5-mobile-v3\.9\.2\\bundle\.verified\.json"
        $validator | Should Match "ocr-models\\screen-ocr-ppocrv5-mobile-v3\.9\.2\\orientation\\pp-lcnet_x0_25_textline_ori\.onnx"
        $validator | Should Match '(?s)Every process that speaks the protocol.*SayFlex\.Ocr\.exe'
        $generator | Should Match 'screen-ocr-ppocrv5-mobile-v3\.9\.2'
        $notice | Should Match 'screen-ocr-ppocrv5-mobile-v3\.9\.2'
        $generator | Should Match 'github\.com/GreatV/oar-ocr/releases/tag/v0\.3\.0'
        $notice | Should Match 'github\.com/GreatV/oar-ocr/releases/tag/v0\.3\.0'
        $notice | Should Not Match '(?m)^## HY-MT2'
    }
}

Describe 'SayFlex Compact translation catalog' {
    It 'pins every supported compact Firefox language pack without bundling another runtime' {
        $catalogPath = Join-Path $PSScriptRoot '..\..\crates\translation-engine\models\catalog.json'
        $catalog = Get-Content -LiteralPath $catalogPath -Raw | ConvertFrom-Json
        $compact = @($catalog.packs | Where-Object tier -eq 'compact')
        $expected = @(
            'firefox-ru-en-v3.1', 'firefox-uk-en-v3', 'firefox-es-en-v3',
            'firefox-pt-en-v3', 'firefox-de-en-v3', 'firefox-fr-en-v3',
            'firefox-it-en-v3', 'firefox-zh-hans-en-v3', 'firefox-zh-hant-en-v3',
            'firefox-ja-en-v3', 'firefox-ko-en-v3', 'firefox-hi-en-v3',
            'firefox-ar-en-v3', 'firefox-pl-en-v3', 'firefox-cs-en-v3', 'firefox-tr-en-v3'
        )
        $generator = Get-Content -LiteralPath (
            Join-Path $PSScriptRoot '..\generate-third-party-notices.ps1'
        ) -Raw
        $notice = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\..\THIRD_PARTY_NOTICES.md') -Raw
        $validator = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\validate-release.ps1') -Raw

        $catalog.schema_version | Should Be 4
        $compact.Count | Should Be 16
        @($compact.id | Sort-Object) -join ',' | Should Be (@($expected | Sort-Object) -join ',')
        foreach ($pack in $compact) {
            $pack.license | Should Be 'MPL-2.0'
            @($pack.backend.directions).Count | Should Be 2
            (@($pack.languages) -contains 'english') | Should Be $true
            @($pack.artifacts).Count | Should BeGreaterThan 5
            @($pack.artifacts | Where-Object {
                $_.compression -eq 'zstd' -and
                $_.url -match '^https://firefox-settings-attachments\.cdn\.mozilla\.net/main-workspace/translations-models-v2/[^/]+\.zst$' -and
                $_.bytes -gt 0 -and
                $_.sha256 -match '^[0-9a-f]{64}$' -and
                $_.expanded_bytes -gt 0 -and
                $_.expanded_sha256 -match '^[0-9a-f]{64}$'
            }).Count | Should Be @($pack.artifacts).Count
        }
        $generator | Should Match 'fxtranslate'
        $generator | Should Match 'Firefox Translations'
        $notice | Should Match '(?s)fxtranslate.*MPL-2\.0'
        $notice | Should Match '(?s)Firefox Translations.*installed separately on demand'
        $validator | Should Match 'expectedCompactIds'
        $validator | Should Match 'Python\|WASM\|MKL'
    }

    It 'provides both directions and their exact files for Polish, Czech, and Turkish' {
        $catalogPath = Join-Path $PSScriptRoot '..\..\crates\translation-engine\models\catalog.json'
        $catalog = Get-Content -LiteralPath $catalogPath -Raw | ConvertFrom-Json
        $expected = [ordered]@{ pl = 'polish'; cs = 'czech'; tr = 'turkish' }
        foreach ($code in $expected.Keys) {
            $language = $expected[$code]
            $pack = @($catalog.packs | Where-Object id -eq "firefox-$code-en-v3")
            $pack.Count | Should Be 1
            ($pack[0].languages -join ',') | Should Be "english,$language"
            ($pack[0].recommended_locales -join ',') | Should Be $code
            $pack[0].backend.kind | Should Be 'firefox'
            $forward, $reverse = $pack[0].backend.directions
            "$($forward.source),$($forward.target)" | Should Be "english,$language"
            "$($reverse.source),$($reverse.target)" | Should Be "$language,english"
            $paths = @()
            foreach ($direction in @(
                @{ Data = $forward; Prefix = "en-$code" },
                @{ Data = $reverse; Prefix = "$code-en" }
            )) {
                $prefix = $direction.Prefix
                $direction.Data.model_file | Should Be "$prefix/model.bin"
                $direction.Data.source_vocab_file | Should Be "$prefix/vocab.spm"
                $direction.Data.target_vocab_file | Should Be "$prefix/vocab.spm"
                $direction.Data.shortlist_file | Should Be "$prefix/lex.bin"
                $paths += @("$prefix/model.bin", "$prefix/vocab.spm", "$prefix/lex.bin")
            }
            (@($pack[0].artifacts.relative_path | Sort-Object) -join ',') |
                Should Be (@($paths | Sort-Object) -join ',')
        }
        foreach ($id in @('qwen35-4b-q4', 'qwen35-9b-q4')) {
            $pack = @($catalog.packs | Where-Object id -eq $id)
            $pack.Count | Should Be 1
            foreach ($language in $expected.Values) {
                (@($pack[0].languages) -contains $language) | Should Be $true
            }
        }
        foreach ($id in @('hy-mt3-7b-q4', 'hy-mt3-30b-a3b-q4', 'qingqiu-mt-9b-q4')) {
            $pack = @($catalog.packs | Where-Object id -eq $id)
            $pack.Count | Should Be 1
            ($pack[0].backend.prompt -in @('hy_mt', 'qingqiu')) | Should Be $true
        }
    }
}

Describe 'SayFlex installed smoke contract' {
    It 'publishes one authoritative interactive check catalog' {
        Get-Command Get-SayFlexInteractiveSmokeCheckIds -ErrorAction SilentlyContinue |
            Should Not BeNullOrEmpty
        Get-Command Get-SayFlexAutomatedSmokeCheckIds -ErrorAction SilentlyContinue |
            Should Not BeNullOrEmpty
    }

    It 'requires every release interaction and translation outcome separately' {
        $actual = @(Get-SayFlexInteractiveSmokeCheckIds)
        $expected = @(
            'dictation_editor'
            'dictation_browser'
            'dictation_terminal'
            'clipboard_delayed_image_firefox'
            'clipboard_delayed_image_telegram'
            'translation_popup'
            'translation_orig'
            'translation_dual'
            'translation_pin_resize'
            'translation_multi_pin'
            'translation_click_away'
            'translation_quota_fallback'
            'translation_bad_key'
            'translation_no_providers'
            'translation_timeout'
            'translation_unsupported_pair'
            'translation_empty_source'
            'translation_ctrl_enter'
            'translation_copy'
            'translation_swap'
            'microphone_switch'
            'provider_fallback'
            'settings_wheel_touchpad_rail'
            'recording_visuals'
            'screen_translation_capture'
            'screen_translation_orig_dual'
            'screen_translation_on_image'
            'screen_translation_edit_save_retry'
            'screen_translation_glossary_rules'
            'screen_translation_context_fallback'
            'screen_translation_retention'
            'screen_translation_monitor_dpi'
            'screen_translation_ocr_restart'
            'resource_release_reload'
            'gpu_counters_localized'
            'fresh_install'
            'upgrade_install'
        )

        ($actual -join ',') | Should Be ($expected -join ',')
        (@(Get-SayFlexAutomatedSmokeCheckIds) -join ',') |
            Should Be 'clipboard_delayed_image_fixture'
    }

    It 'documents every interactive check in release checklist order' {
        $checklist = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\..\..\docs\release-checklist.md') -Raw
        $ids = @([regex]::Matches($checklist, '(?m)^\| `([a-z0-9_]+)` \|') | ForEach-Object {
            $_.Groups[1].Value
        })

        ($ids -join ',') | Should Be (@(Get-SayFlexInteractiveSmokeCheckIds) -join ',')
    }

    It 'keeps witnessed evidence schema aligned with the interactive catalog' {
        $schema = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\smoke-evidence.schema.json') -Raw |
            ConvertFrom-Json
        $schemaIds = @($schema.properties.checks.properties.PSObject.Properties.Name | Sort-Object)
        $interactiveIds = @(Get-SayFlexInteractiveSmokeCheckIds | Sort-Object)

        ($schemaIds -join ',') | Should Be ($interactiveIds -join ',')
    }
}

Describe 'SayFlex installer artifact validation' {
    It 'reuses the existing install directory during an in-place upgrade' {
        $installerScript = Get-Content -LiteralPath (
            Join-Path $PSScriptRoot '..\..\installer\SayFlex.iss'
        ) -Raw

        $installerScript | Should Match '(?m)^UsePreviousAppDir=yes\r?$'
        # Both branches are compiled and checked in test-nvidia-packaging.Tests.ps1:
        # the isolated test product deliberately does not reuse another directory.
    }

    It 'never removes a legacy path when it is the active install directory' {
        $installerScript = Get-Content -LiteralPath (
            Join-Path $PSScriptRoot '..\..\installer\SayFlex.iss'
        ) -Raw

        $installerScript | Should Match 'function CanonicalInstallPath\('
        $installerScript | Should Match 'PathNormalizeSlashes\(ExpandFileName\(Path\)\)'
        $installerScript | Should Match 'CompareText\(CanonicalInstallPath\(LegacyDir\), CurrentDir\) <> 0'

        function Get-TestCanonicalInstallPath([string]$Path) {
            $canonical = [System.IO.Path]::GetFullPath($Path.Replace('/', '\')).TrimEnd('\')
            while ($canonical.EndsWith('.') -or $canonical.EndsWith(' ')) {
                $canonical = $canonical.Substring(0, $canonical.Length - 1)
            }
            $canonical.ToUpperInvariant()
        }

        $styleFlex = Join-Path $TestDrive 'Programs\StyleFlex'
        $cases = @(
            $styleFlex,
            $styleFlex.ToUpperInvariant(),
            ($styleFlex + '\'),
            ($styleFlex.Replace('\', '/')),
            ($styleFlex + '.')
        )
        $expected = Get-TestCanonicalInstallPath $styleFlex
        foreach ($case in $cases) {
            (Get-TestCanonicalInstallPath $case) | Should Be $expected
        }
    }

    It 'rejects a staged executable whose Windows identity names another file' {
        $validator = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\validate-release.ps1') -Raw

        $validator | Should Match '\$info\.OriginalFilename\s+-ne\s+\$name'
        $validator | Should Match 'reports original filename'
    }

    BeforeEach {
        $script:fixture = Join-Path $TestDrive 'SayFlex-0.7.0-win-x64-setup.exe'
        [System.IO.File]::WriteAllBytes($script:fixture, [byte[]](1, 2, 3, 4))
        $hash = (Get-FileHash -LiteralPath $script:fixture -Algorithm SHA256).Hash
        Set-Content -LiteralPath "$script:fixture.sha256" -Encoding ascii -NoNewline -Value (
            "$hash  $([System.IO.Path]::GetFileName($script:fixture))"
        )
    }

    It 'rejects a stale installer name' {
        $stale = Join-Path $TestDrive 'SayFlex-0.6.3-win-x64-setup.exe'
        Move-Item -LiteralPath $script:fixture -Destination $stale
        Move-Item -LiteralPath "$script:fixture.sha256" -Destination "$stale.sha256"

        $failures = @(Get-InstallerArtifactFailures -InstallerPath $stale -ExpectedVersion '0.7.0')

        ($failures -join "`n") | Should Match 'not the 0.7.0 installer'
    }

    It 'rejects a checksum copied from another installer' {
        Set-Content -LiteralPath "$script:fixture.sha256" -Encoding ascii -NoNewline -Value (
            ('0' * 64) + '  SayFlex-0.7.0-win-x64-setup.exe'
        )

        $failures = @(Get-InstallerArtifactFailures -InstallerPath $script:fixture -ExpectedVersion '0.7.0')

        ($failures -join "`n") | Should Match 'does not match its .sha256'
    }

    It 'rejects an installer changed after its sidecar was written' {
        [System.IO.File]::AppendAllText($script:fixture, 'changed')

        $failures = @(Get-InstallerArtifactFailures -InstallerPath $script:fixture -ExpectedVersion '0.7.0')

        ($failures -join "`n") | Should Match 'does not match its .sha256'
    }

    It 'rejects an unsigned public installer' {
        $failures = @(
            Get-InstallerArtifactFailures `
                -InstallerPath $script:fixture `
                -ExpectedVersion '0.7.0' `
                -RequireSignature
        )

        ($failures -join "`n") | Should Match 'valid Authenticode signature'
    }
}

Describe 'SayFlex witnessed smoke evidence validation' {
    BeforeEach {
        $script:allowed = @('dictation_editor', 'translation_popup')
        $script:evidence = [pscustomobject]@{
            schema_version = 1
            product = 'SayFlex'
            version = '0.7.0'
            git_commit = ('a' * 40)
            installer_sha256 = ('b' * 64)
            witnessed_utc = '2026-09-10T12:30:00Z'
            checks = [pscustomobject]@{
                dictation_editor = [pscustomobject]@{ status = 'PASS'; detail = 'witnessed' }
            }
        }
    }

    It 'accepts evidence bound to the exact artifact' {
        $failures = @(Get-SmokeEvidenceFailures `
            -Evidence $script:evidence `
            -ExpectedVersion '0.7.0' `
            -ExpectedCommit ('a' * 40) `
            -ExpectedInstallerSha256 ('b' * 64) `
            -AllowedChecks $script:allowed)

        $failures | Should BeNullOrEmpty
    }

    It 'accepts a deserialized timestamp under a non-US culture and rejects invalid text' {
        $previousCulture = [Threading.Thread]::CurrentThread.CurrentCulture
        try {
            [Threading.Thread]::CurrentThread.CurrentCulture = [Globalization.CultureInfo]::GetCultureInfo('de-DE')
            foreach ($case in @(
                @{ Timestamp = [DateTime]::new(2026, 11, 30, 19, 22, 51, [DateTimeKind]::Utc); Valid = $true }
                @{ Timestamp = [DateTimeOffset]::new(2026, 11, 30, 19, 22, 51, [TimeSpan]::FromHours(1)); Valid = $true }
                @{ Timestamp = '2026-11-30T19:22:51+01:00'; Valid = $true }
                @{ Timestamp = 'not-a-timestamp'; Valid = $false }
            )) {
                $script:evidence.witnessed_utc = $case.Timestamp
                $arguments = @{
                    Evidence = $script:evidence
                    ExpectedVersion = '0.7.0'
                    ExpectedCommit = 'a' * 40
                    ExpectedInstallerSha256 = 'b' * 64
                    AllowedChecks = $script:allowed
                }
                $failures = @(Get-SmokeEvidenceFailures @arguments)
                if ($case.Valid) { $failures | Should BeNullOrEmpty }
                else { ($failures -join "`n") | Should Match 'witnessed_utc' }
            }
        } finally {
            [Threading.Thread]::CurrentThread.CurrentCulture = $previousCulture
        }
    }

    It 'rejects stale evidence even when every claimed check passes' {
        $script:evidence.version = '0.6.3'
        $script:evidence.git_commit = ('c' * 40)
        $script:evidence.installer_sha256 = ('d' * 64)

        $failures = @(Get-SmokeEvidenceFailures `
            -Evidence $script:evidence `
            -ExpectedVersion '0.7.0' `
            -ExpectedCommit ('a' * 40) `
            -ExpectedInstallerSha256 ('b' * 64) `
            -AllowedChecks $script:allowed)

        ($failures -join "`n") | Should Match 'version'
        ($failures -join "`n") | Should Match 'commit'
        ($failures -join "`n") | Should Match 'installer SHA-256'
    }

    It 'requires two distinct witnessed scale percentages for a DPI pass' {
        foreach ($case in @(
            @{ Status = 'PASS'; Scales = '[100,125]'; Valid = $true }
            @{ Status = 'PASS'; Scales = '[100,112.5,150]'; Valid = $true }
            @{ Status = 'PASS'; Valid = $false }
            @{ Status = 'PASS'; Scales = '[]'; Valid = $false }
            @{ Status = 'PASS'; Scales = '[100]'; Valid = $false }
            @{ Status = 'PASS'; Scales = '[100,100.0]'; Valid = $false }
            @{ Status = 'PASS'; Scales = '[100,"125"]'; Valid = $false }
            @{ Status = 'PASS'; Scales = '[100,true]'; Valid = $false }
            @{ Status = 'PASS'; Scales = '[100,0]'; Valid = $false }
            @{ Status = 'PASS'; Scales = '125'; Valid = $false }
            @{ Status = 'BLOCKED'; Scales = '[100]'; Valid = $true }
            @{ Status = 'NOT_RUN'; Valid = $true }
        )) {
            $fields = if ($case.ContainsKey('Scales')) { ', "scale_percentages": ' + $case.Scales } else { '' }
            $script:evidence.checks = ('{"screen_translation_monitor_dpi":{"status":"' + $case.Status +
                '","detail":"witnessed capture"' + $fields + '}}') | ConvertFrom-Json
            $failures = @(Get-SmokeEvidenceFailures -Evidence $script:evidence -ExpectedVersion '0.7.0' `
                -ExpectedCommit ('a' * 40) -ExpectedInstallerSha256 ('b' * 64) -AllowedChecks @('screen_translation_monitor_dpi'))
            if ($case.Valid) { $failures | Should BeNullOrEmpty }
            else { ($failures -join "`n") | Should Match 'scale_percentages' }
        }
    }

    It 'rejects unknown checks and attempts to override artifact identity' {
        $script:evidence.checks = [pscustomobject]@{
            artifact_identity = [pscustomobject]@{ status = 'PASS'; detail = 'trust me' }
            invented_check = [pscustomobject]@{ status = 'PASS'; detail = 'trust me too' }
        }

        $failures = @(Get-SmokeEvidenceFailures `
            -Evidence $script:evidence `
            -ExpectedVersion '0.7.0' `
            -ExpectedCommit ('a' * 40) `
            -ExpectedInstallerSha256 ('b' * 64) `
            -AllowedChecks $script:allowed)

        ($failures -join "`n") | Should Match 'artifact_identity'
        ($failures -join "`n") | Should Match 'invented_check'
    }

    It 'retains witnessed scale percentages in the installed smoke receipt' {
        $runner = [System.Management.Automation.Language.Parser]::ParseFile(
            (Join-Path $PSScriptRoot '..\smoke-installed.ps1'), [ref]$null, [ref]$null)
        $setResult = $runner.Find({ param($node)
            $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Set-SmokeResult'
        }, $true)
        $copyChecks = $runner.Find({ param($node)
            $node -is [System.Management.Automation.Language.ForEachStatementAst] -and
            $node.Condition.Extent.Text -eq '$evidence.checks.PSObject.Properties'
        }, $true)
        $script:checks = [ordered]@{}
        $evidence = '{"checks":{"screen_translation_monitor_dpi":{"status":"PASS","detail":"aligned","scale_percentages":[100,125]},"dictation_editor":{"status":"PASS","detail":"witnessed"}}}' |
            ConvertFrom-Json
        & ([scriptblock]::Create($setResult.Extent.Text + "`n" + $copyChecks.Extent.Text))
        ($script:checks.screen_translation_monitor_dpi.scale_percentages -join ',') | Should Be '100,125'
        $script:checks.dictation_editor.Contains('scale_percentages') | Should Be $false
    }

    It 'requires distinct numeric scale measurements for PASS in the evidence schema' {
        $schema = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\smoke-evidence.schema.json') -Raw | ConvertFrom-Json
        $ref = $schema.properties.checks.properties.screen_translation_monitor_dpi.'$ref'
        $rule = $schema.'$defs'.($ref.Split('/')[-1])
        $scales = $rule.properties.scale_percentages
        $scales.type | Should Be 'array'
        $scales.uniqueItems | Should Be $true
        $scales.items.type | Should Be 'number'
        $scales.items.exclusiveMinimum | Should Be 0
        $rule.if.properties.status.const | Should Be 'PASS'
        $rule.then.required -contains 'scale_percentages' | Should Be $true
        $rule.then.properties.scale_percentages.minItems | Should Be 2
        $rule.required -contains 'scale_percentages' | Should Be $false
    }
}

Describe 'SayFlex delayed clipboard image evidence validation' {
    BeforeEach {
        $script:imageHash = ('a' * 64)
        $script:receipt = [pscustomobject]@{
            schema_version = 2
            product = 'SayFlex'
            input_host_sha256 = ('b' * 64)
            witnessed_utc = '2026-09-19T12:30:00Z'
            cases = @(
                0, 1, 10, 60 | ForEach-Object {
                    [pscustomobject]@{
                        provider_process = 'SayFlex.DelayedImageProvider'
                        consumer_process = 'FixtureConsumer'
                        delay_seconds = $_
                        source_sha256 = $script:imageHash
                        received_sha256 = $script:imageHash
                        responsive = $true
                        provider_probe_exit_code = 0
                        input_host_exit_code = 0
                        consumer_probe_exit_code = 0
                        status = 'PASS'
                    }
                }
            )
            competitive_copy = [pscustomobject]@{
                materialized_by_non_target = $true
                expected_text = 'USER_COPY_MUST_WIN'
                received_text = 'USER_COPY_MUST_WIN'
                source_sha256 = $script:imageHash
                received_sha256 = $script:imageHash
                input_host_exit_code = 1
                consumer_probe_exit_code = 0
                status = 'PASS'
            }
        }
    }

    It 'accepts exactly one successful case for every required delay and consumer' {
        $failures = @(Get-DelayedClipboardImageReceiptFailures `
            -Receipt $script:receipt `
            -ExpectedDelays @(0, 1, 10, 60) `
            -ExpectedConsumers @('FixtureConsumer'))

        $failures | Should BeNullOrEmpty
    }

    It 'accepts a receipt timestamp after a JSON round trip converts it to DateTime' {
        $roundTripped = $script:receipt | ConvertTo-Json -Depth 6 | ConvertFrom-Json

        $failures = @(Get-DelayedClipboardImageReceiptFailures `
            -Receipt $roundTripped `
            -ExpectedDelays @(0, 1, 10, 60) `
            -ExpectedConsumers @('FixtureConsumer'))

        $failures | Should BeNullOrEmpty
    }

    It 'rejects missing delays, changed images, an unresponsive consumer, and failed probes' {
        $script:receipt.cases = @($script:receipt.cases | Where-Object delay_seconds -ne 10)
        $script:receipt.cases[0].received_sha256 = ('c' * 64)
        $script:receipt.cases[1].responsive = $false
        $script:receipt.cases[2].consumer_probe_exit_code = 5

        $failures = @(Get-DelayedClipboardImageReceiptFailures `
            -Receipt $script:receipt `
            -ExpectedDelays @(0, 1, 10, 60) `
            -ExpectedConsumers @('FixtureConsumer'))

        ($failures -join "`n") | Should Match 'delay 10'
        ($failures -join "`n") | Should Match 'image hash'
        ($failures -join "`n") | Should Match 'responsive'
        ($failures -join "`n") | Should Match 'consumer probe exit code'
    }

    It 'rejects null competitive Copy evidence even when all delayed cases passed' {
        $script:receipt.competitive_copy = $null
        $persisted = $script:receipt | ConvertTo-Json -Depth 6 | ConvertFrom-Json

        $failures = @(Get-DelayedClipboardImageReceiptFailures `
            -Receipt $persisted `
            -ExpectedDelays @(0, 1, 10, 60) `
            -ExpectedConsumers @('FixtureConsumer'))

        $failures.Count | Should Be 1
        $failures[0] | Should Be 'delayed-image receipt is missing competitive Copy evidence'
    }

    It 'rejects a competitive Copy that was overwritten or accepted as delivered' {
        $script:receipt.competitive_copy.received_text = 'OLDER_CLIPBOARD'
        $script:receipt.competitive_copy.received_sha256 = ('c' * 64)
        $script:receipt.competitive_copy.input_host_exit_code = 0

        $failures = @(Get-DelayedClipboardImageReceiptFailures `
            -Receipt $script:receipt `
            -ExpectedDelays @(0, 1, 10, 60) `
            -ExpectedConsumers @('FixtureConsumer'))

        ($failures -join "`n") | Should Match 'competitive Copy text'
        ($failures -join "`n") | Should Match 'competitive Copy image'
        ($failures -join "`n") | Should Match 'superseded insertion'
    }

    It 'validates a complete persisted receipt through the public smoke command' {
        $receiptPath = Join-Path $TestDrive 'delayed-image-receipt.json'
        $script:receipt | ConvertTo-Json -Depth 6 |
            Set-Content -LiteralPath $receiptPath -Encoding utf8

        & powershell.exe -NoProfile -ExecutionPolicy Bypass `
            -File (Join-Path $PSScriptRoot '..\test-delayed-clipboard-image.ps1') `
            -ValidateReceiptPath $receiptPath

        $LASTEXITCODE | Should Be 0
    }
}

Describe 'SayFlex installed smoke channel selection' {
    BeforeEach {
        $originalLocalAppData = $env:LOCALAPPDATA
        $fixture = Join-Path $TestDrive ([guid]::NewGuid().ToString('N'))
        $scripts = Join-Path $fixture 'scripts'
        $distribution = Join-Path $fixture 'dist'
        $env:LOCALAPPDATA = Join-Path $fixture 'local'
        $runner = Join-Path $scripts 'smoke-installed.ps1'
        New-Item -ItemType Directory -Path $scripts | Out-Null
        foreach ($name in @('smoke-installed.ps1', 'release-validation.psm1')) {
            Copy-Item -LiteralPath (Join-Path $PSScriptRoot "..\$name") -Destination $scripts
        }
        # Replace only the OS registration lookup in this copied test module.
        @'
function Get-SayFlexInstalledApplication {
    param([switch]$TestNvidia)
    $name = if ($TestNvidia) { 'test-registration.json' } else { 'production-registration.json' }
    $entry = Get-Content -LiteralPath (Join-Path $PSScriptRoot $name) -Raw | ConvertFrom-Json
    $options = @{ AppPath = $entry.AppPath; InstallLocation = $entry.InstallLocation; TestNvidia = $TestNvidia }
    [pscustomobject]@{ Directory = (Resolve-SayFlexRegisteredInstallDirectory @options); Version = '0.8.12' }
}
'@ | Add-Content -LiteralPath (Join-Path $scripts 'release-validation.psm1')
        # Capture the subprocess boundary. No real release probes or registry reads run.
        @'
param([string]$AppDirectory, [switch]$Installed, [switch]$TestNvidia, [string]$InstallerPath,
    [string]$ExpectedInstalledDirectory)
[pscustomobject]@{
    staged = $AppDirectory
    installed = [bool]$Installed
    installed_directory = $ExpectedInstalledDirectory
    test_channel = [bool]$TestNvidia
    installer = $InstallerPath
} | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $PSScriptRoot 'call.json')
if ([bool]$TestNvidia -ne (Test-Path -LiteralPath (Join-Path $AppDirectory 'sayflex-test-channel'))) { exit 1 }
if ($InstallerPath) {
    Import-Module (Join-Path $PSScriptRoot 'release-validation.psm1')
    $version = (Get-Content -LiteralPath (Join-Path $AppDirectory 'build-manifest.json') -Raw | ConvertFrom-Json).version
    if (@(Get-InstallerArtifactFailures -InstallerPath $InstallerPath -ExpectedVersion $version).Count) { exit 1 }
}
'@ | Set-Content -LiteralPath (Join-Path $scripts 'validate-release.ps1')
        foreach ($dist in @($distribution, (Join-Path $distribution 'test-nvidia'))) {
            $stage = Join-Path $dist 'app'
            New-Item -ItemType Directory -Path $stage -Force | Out-Null
            @{version='0.8.12'; git_commit=('a' * 40)} | ConvertTo-Json |
                Set-Content -LiteralPath (Join-Path $stage 'build-manifest.json')
        }
        Set-Content -LiteralPath (Join-Path $distribution 'test-nvidia\app\sayflex-test-channel') -Value 'test-nvidia'
        $productionInstall = Join-Path $env:LOCALAPPDATA 'Programs\SayFlex'
        $testInstall = Join-Path $env:LOCALAPPDATA 'Programs\SayFlex-Test-Nvidia'
        New-Item -ItemType Directory -Path $productionInstall, $testInstall -Force | Out-Null
        $productionRegistration = Join-Path $scripts 'production-registration.json'
        $testRegistration = Join-Path $scripts 'test-registration.json'
        @{AppPath=$productionInstall; InstallLocation=$productionInstall} | ConvertTo-Json |
            Set-Content -LiteralPath $productionRegistration
        @{AppPath=$testInstall; InstallLocation=$testInstall} | ConvertTo-Json |
            Set-Content -LiteralPath $testRegistration
    }
    AfterEach { $env:LOCALAPPDATA = $originalLocalAppData }

    It 'validates each default install and records its canonical profile in a separate receipt' {
        foreach ($testChannel in @($false, $true)) {
            $options = if ($testChannel) { @{TestNvidia=$true} } else { @{} }
            & $runner @options
            $dist = if ($testChannel) { Join-Path $distribution 'test-nvidia' } else { $distribution }
            $name = if ($testChannel) { 'SayFlex-Test-Nvidia' } else { 'SayFlex' }
            $channel = if ($testChannel) { 'test-nvidia' } else { 'production' }
            $receipt = Get-Content -LiteralPath (Join-Path $dist 'smoke-receipt.json') -Raw | ConvertFrom-Json
            $call = Get-Content -LiteralPath (Join-Path $scripts 'call.json') -Raw | ConvertFrom-Json
            $call.installed | Should Be $true
            $call.test_channel | Should Be $testChannel
            $call.staged | Should Be (Join-Path $dist 'app')
            $receipt.channel | Should Be $channel
            $receipt.staged_directory | Should Be $call.staged
            $receipt.installed_directory | Should Be (Join-Path $env:LOCALAPPDATA "Programs\$name")
            $call.installed_directory | Should Be $receipt.installed_directory
            $receipt.canonical_profile_directory | Should Be (Join-Path $env:LOCALAPPDATA $name)
            $receipt.canonical_profile_directory | Should Not Exist
            $receipt.checks.artifact_identity.status | Should Be 'PASS'
        }
        $production = Get-Content -LiteralPath (Join-Path $distribution 'smoke-receipt.json') -Raw | ConvertFrom-Json
        $production.channel | Should Be 'production'
    }

    It 'uses the registered custom directory even when the previous default still exists' {
        $custom = Join-Path $fixture 'Custom SayFlex'
        New-Item -ItemType Directory -Path $custom | Out-Null
        @{AppPath="$custom\"; InstallLocation=$custom} | ConvertTo-Json |
            Set-Content -LiteralPath $productionRegistration

        { & $runner -AppDirectory $productionInstall } | Should Throw 'installed directory'
        & $runner -AppDirectory $custom
        $call = Get-Content -LiteralPath (Join-Path $scripts 'call.json') -Raw | ConvertFrom-Json
        $call.installed_directory | Should Be $custom
        $receipt = Get-Content -LiteralPath (Join-Path $distribution 'smoke-receipt.json') -Raw |
            ConvertFrom-Json
        $receipt.installed_directory | Should Be $custom
        $receipt.canonical_profile_directory | Should Be (Join-Path $env:LOCALAPPDATA 'SayFlex')
    }

    It 'rejects conflicting, invalid, and missing registered paths' {
        @{AppPath="$productionInstall\custom"; InstallLocation=$productionInstall} | ConvertTo-Json |
            Set-Content -LiteralPath $productionRegistration
        { & $runner } | Should Throw 'registration paths disagree'

        @{AppPath='relative\SayFlex'; InstallLocation=$productionInstall} | ConvertTo-Json |
            Set-Content -LiteralPath $productionRegistration
        { & $runner } | Should Throw 'invalid installed directory'

        @{AppPath=$null; InstallLocation=$null} | ConvertTo-Json |
            Set-Content -LiteralPath $productionRegistration
        { & $runner } | Should Throw 'does not specify the installed directory'
    }

    It 'rejects a registered directory belonging to the other channel' {
        @{AppPath=$testInstall; InstallLocation=$null} | ConvertTo-Json |
            Set-Content -LiteralPath $productionRegistration
        { & $runner } | Should Throw 'outside its channel'

        @{AppPath=$null; InstallLocation=$productionInstall} | ConvertTo-Json |
            Set-Content -LiteralPath $testRegistration
        { & $runner -TestNvidia } | Should Throw 'outside its channel'
    }

    It 'rejects either opposite-channel installed directory before recording an artifact pass' {
        { & $runner -AppDirectory $testInstall } | Should Throw 'installed directory'
        { & $runner -TestNvidia -AppDirectory $productionInstall } | Should Throw 'installed directory'
        (Join-Path $scripts 'call.json') | Should Not Exist
        (Join-Path $distribution 'smoke-receipt.json') | Should Not Exist
        (Join-Path $distribution 'test-nvidia\smoke-receipt.json') | Should Not Exist
    }

    It 'passes the exact installer path and records its digest even under a different filename' {
        $installerName = 'backup-0.8.12-local-copy.exe'
        $installerPath = Join-Path $fixture $installerName
        Set-Content -LiteralPath $installerPath -Value 'test-nvidia installer fixture'
        $sha = (Get-FileHash -LiteralPath $installerPath -Algorithm SHA256).Hash
        Set-Content -LiteralPath "$installerPath.sha256" -Value "$sha  $installerName"
        & $runner -TestNvidia -AppDirectory "$testInstall\..\SayFlex-Test-Nvidia\" -InstallerPath $installerPath
        $call = Get-Content -LiteralPath (Join-Path $scripts 'call.json') -Raw | ConvertFrom-Json
        $call.installer | Should Be $installerPath
        $receipt = Get-Content -LiteralPath (Join-Path $distribution 'test-nvidia\smoke-receipt.json') -Raw | ConvertFrom-Json
        $receipt.installer_sha256 | Should Be $sha
        $receipt.checks.artifact_identity.status | Should Be 'PASS'
    }
}

Describe 'SayFlex installed smoke runner wiring' {
    It 'imports the evidence validator it invokes' {
        $runner = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\smoke-installed.ps1') -Raw

        $runner | Should Match 'Import-Module \$validationModule -Force'
        $runner | Should Match 'Get-SmokeEvidenceFailures'
        $runner | Should Match 'Get-DelayedClipboardImageReceiptFailures'
        $runner | Should Match 'DelayedImageReceiptPath'
    }

    It 'records the exact installer hash without requiring witnessed evidence' {
        $runner = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\smoke-installed.ps1') -Raw

        $runner | Should Match '\$installerHash = if \(-not \[string\]::IsNullOrWhiteSpace\(\$InstallerPath\)'
        $runner | Should Match 'installer_sha256 = \$installerHash'
    }
}

Describe 'SayFlex MSIX layout validation' {
    BeforeEach {
        $fixtureId = [Guid]::NewGuid().ToString('N')
        $script:staged = Join-Path $TestDrive "$fixtureId\staged"
        $script:layout = Join-Path $TestDrive "$fixtureId\layout"
        New-Item -ItemType Directory -Path $script:staged, $script:layout | Out-Null
        [System.IO.File]::WriteAllText((Join-Path $script:staged 'SayFlex.exe'), 'desktop')
        Copy-Item -LiteralPath (Join-Path $script:staged 'SayFlex.exe') -Destination $script:layout
        $hash = (Get-FileHash -LiteralPath (Join-Path $script:staged 'SayFlex.exe') -Algorithm SHA256).Hash.ToLowerInvariant()
        [ordered]@{
            schema_version = 1
            product = 'SayFlex'
            version = '0.8.0'
            files = @([ordered]@{ path = 'SayFlex.exe'; bytes = 7; sha256 = $hash })
        } | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $script:staged 'build-manifest.json') -Encoding utf8
        Copy-Item -LiteralPath (Join-Path $script:staged 'build-manifest.json') -Destination $script:layout
        New-Item -ItemType Directory -Path (Join-Path $script:layout 'Assets') | Out-Null
        [System.IO.File]::WriteAllText((Join-Path $script:layout 'Assets\StoreLogo.png'), 'logo')
        [System.IO.File]::WriteAllText((Join-Path $script:layout 'Assets\Square44x44Logo.png'), 'logo')
        [System.IO.File]::WriteAllText((Join-Path $script:layout 'Assets\Square150x150Logo.png'), 'logo')
        @'
<?xml version="1.0" encoding="utf-8"?>
<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
         xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10"
         xmlns:rescap="http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities"
         IgnorableNamespaces="uap rescap">
  <Identity Name="qnt-dev.SayFlex" Publisher="CN=SayFlex Development" Version="0.8.0.0" ProcessorArchitecture="x64" />
  <Properties><DisplayName>SayFlex</DisplayName><PublisherDisplayName>SayFlex</PublisherDisplayName><Logo>Assets\StoreLogo.png</Logo></Properties>
  <Dependencies><TargetDeviceFamily Name="Windows.Desktop" MinVersion="10.0.19041.0" MaxVersionTested="10.0.26100.0" /></Dependencies>
  <Resources><Resource Language="en" /></Resources>
  <Applications><Application Id="SayFlex" Executable="SayFlex.exe" EntryPoint="Windows.FullTrustApplication"><uap:VisualElements DisplayName="SayFlex" Description="SayFlex" BackgroundColor="transparent" Square44x44Logo="Assets\Square44x44Logo.png" Square150x150Logo="Assets\Square150x150Logo.png" /></Application></Applications>
  <Capabilities><rescap:Capability Name="runFullTrust" /></Capabilities>
</Package>
'@ | Set-Content -LiteralPath (Join-Path $script:layout 'AppxManifest.xml') -Encoding utf8
    }

    It 'accepts a layout bound to its staged bytes and Partner Center identity' {
        $failures = @(Get-MsixLayoutFailures `
            -LayoutPath $script:layout `
            -BuildManifestPath (Join-Path $script:staged 'build-manifest.json') `
            -ExpectedIdentityName 'qnt-dev.SayFlex' `
            -ExpectedPublisher 'CN=SayFlex Development')

        $failures | Should BeNullOrEmpty
    }

    It 'rejects identity and version drift' {
        [xml]$manifest = Get-Content -LiteralPath (Join-Path $script:layout 'AppxManifest.xml') -Raw
        $manifest.Package.Identity.Name = 'stale.identity'
        $manifest.Package.Identity.Version = '0.7.2.0'
        $manifest.Save((Join-Path $script:layout 'AppxManifest.xml'))

        $failures = @(Get-MsixLayoutFailures `
            -LayoutPath $script:layout `
            -BuildManifestPath (Join-Path $script:staged 'build-manifest.json') `
            -ExpectedIdentityName 'qnt-dev.SayFlex' `
            -ExpectedPublisher 'CN=SayFlex Development')

        ($failures -join "`n") | Should Match 'identity'
        ($failures -join "`n") | Should Match 'version'
    }

    It 'rejects missing, changed, and extra payload files' {
        [System.IO.File]::WriteAllText((Join-Path $script:layout 'SayFlex.exe'), 'changed')
        [System.IO.File]::WriteAllText((Join-Path $script:layout 'stale.dll'), 'extra')

        $failures = @(Get-MsixLayoutFailures `
            -LayoutPath $script:layout `
            -BuildManifestPath (Join-Path $script:staged 'build-manifest.json') `
            -ExpectedIdentityName 'qnt-dev.SayFlex' `
            -ExpectedPublisher 'CN=SayFlex Development')

        ($failures -join "`n") | Should Match 'SayFlex.exe does not match'
        ($failures -join "`n") | Should Match 'unexpected file'
    }

    It 'rejects retired companion payload even when the manifest lists its exact bytes' {
        $manifestPath = Join-Path $script:staged 'build-manifest.json'
        $manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
        $retired = @(
            'SayFlex.Companion.exe', 'SayFlex.Pet.exe', 'sayflex-companion-renderer.exe', 'pet-assets/orb.png',
            'workers/legacy/SayFlex.Companion.exe', 'Assets/legacy/pet-assets/sprites/orb.png'
        )
        foreach ($name in $retired) {
            $path = Join-Path $script:layout $name
            New-Item -ItemType Directory -Path (Split-Path -Parent $path) -Force | Out-Null
            [IO.File]::WriteAllText($path, 'retired')
            $manifest.files += [ordered]@{
                path = $name
                bytes = (Get-Item -LiteralPath $path).Length
                sha256 = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash
            }
        }
        $manifest | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $manifestPath -Encoding utf8
        Copy-Item -LiteralPath $manifestPath -Destination $script:layout -Force
        $identity = @{ ExpectedIdentityName = 'qnt-dev.SayFlex'; ExpectedPublisher = 'CN=SayFlex Development' }
        $layoutFailures = @(Get-MsixLayoutFailures -LayoutPath $script:layout -BuildManifestPath $manifestPath @identity)

        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $msix = Join-Path $TestDrive 'retired.msix'
        [IO.Compression.ZipFile]::CreateFromDirectory($script:layout, $msix)
        $hash = (Get-FileHash -LiteralPath $msix -Algorithm SHA256).Hash
        Set-Content -LiteralPath "$msix.sha256" -Encoding ascii -Value "$hash  retired.msix"
        $packageFailures = @(Get-MsixArtifactFailures -MsixPath $msix -BuildManifestPath $manifestPath -ExpectedVersion '0.8.0' @identity)

        foreach ($name in $retired) {
            ($layoutFailures -join "`n") | Should Match ([regex]::Escape($name))
            ($packageFailures -join "`n") | Should Match ([regex]::Escape($name))
        }
    }

    It 'rejects retired staged files and empty asset directories before probing executables' {
        $validator = Join-Path $PSScriptRoot '..\validate-release.ps1'
        foreach ($name in @('SayFlex.Companion.exe', 'SayFlex.Pet.exe', 'sayflex-companion-renderer.exe', 'pet-assets',
                'workers\legacy\sayflex-companion-renderer.exe', 'assets\legacy\pet-assets')) {
            $fixture = Join-Path $TestDrive ([Guid]::NewGuid().ToString('N'))
            $path = Join-Path $fixture $name
            New-Item -ItemType Directory -Path (Split-Path -Parent $path) -Force | Out-Null
            $type = if ($name -like '*pet-assets') { 'Directory' } else { 'File' }
            New-Item -ItemType $type -Path $path | Out-Null
            $message = try { & $validator -AppDirectory $fixture } catch { $_.Exception.Message }
            $message | Should Match ("retired.*" + [regex]::Escape($name.Replace('\', '/')))
        }
    }

    It 'validates the identity and payload inside the final package' {
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $msix = Join-Path $TestDrive 'SayFlex-0.8.0-win-x64-store-unsigned.msix'
        [System.IO.Compression.ZipFile]::CreateFromDirectory($script:layout, $msix)
        $hash = (Get-FileHash -LiteralPath $msix -Algorithm SHA256).Hash
        Set-Content -LiteralPath "$msix.sha256" -Encoding ascii -NoNewline -Value (
            "$hash  $([System.IO.Path]::GetFileName($msix))"
        )

        $failures = @(Get-MsixArtifactFailures `
            -MsixPath $msix `
            -BuildManifestPath (Join-Path $script:staged 'build-manifest.json') `
            -ExpectedVersion '0.8.0' `
            -ExpectedIdentityName 'qnt-dev.SayFlex' `
            -ExpectedPublisher 'CN=SayFlex Development')

        $failures | Should BeNullOrEmpty
    }

    It 'rejects a different same-version package with a matching internal build manifest' {
        $expected = Join-Path $script:staged 'build-manifest.json'
        $embedded = Join-Path $script:layout 'build-manifest.json'
        $desktop = Join-Path $script:layout 'SayFlex.exe'
        [IO.File]::WriteAllText($desktop, 'second build')
        $manifest = Get-Content -LiteralPath $embedded -Raw | ConvertFrom-Json
        $manifest.files[0].bytes = (Get-Item -LiteralPath $desktop).Length
        $manifest.files[0].sha256 = (Get-FileHash -LiteralPath $desktop -Algorithm SHA256).Hash.ToLowerInvariant()
        $manifest | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $embedded -Encoding utf8
        $identity = @{ ExpectedIdentityName = 'qnt-dev.SayFlex'; ExpectedPublisher = 'CN=SayFlex Development' }
        $layoutFailures = @(Get-MsixLayoutFailures -LayoutPath $script:layout -BuildManifestPath $expected @identity)

        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $msix = Join-Path $TestDrive 'SayFlex-0.8.0-win-x64-other-unsigned.msix'
        [IO.Compression.ZipFile]::CreateFromDirectory($script:layout, $msix)
        $hash = (Get-FileHash -LiteralPath $msix -Algorithm SHA256).Hash
        Set-Content -LiteralPath "$msix.sha256" -Encoding ascii -Value "$hash  $([IO.Path]::GetFileName($msix))"
        $packageFailures = @(Get-MsixArtifactFailures -MsixPath $msix -BuildManifestPath $expected -ExpectedVersion '0.8.0' @identity)

        ($layoutFailures -join "`n") | Should Match 'build-manifest.json differs from the staged build manifest'
        ($packageFailures -join "`n") | Should Match 'build-manifest.json differs from the staged build manifest'
    }
}
