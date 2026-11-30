$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSScriptRoot '..\release-validation.psm1') -Force

Describe 'Desktop build feature isolation' {
    It 'builds the desktop alone after the workspace and before staging any binary' {
        $errors = $null
        $ast = [System.Management.Automation.Language.Parser]::ParseFile(
            (Join-Path $PSScriptRoot '..\publish.ps1'), [ref]$null, [ref]$errors)
        $errors | Should BeNullOrEmpty
        $builds = @($ast.FindAll({ param($node)
            $node -is [System.Management.Automation.Language.CommandAst] -and
            $node.CommandElements[0] -is [System.Management.Automation.Language.VariableExpressionAst] -and
            $node.CommandElements[0].VariablePath.UserPath -eq 'cargoPath' -and
            $node.CommandElements[1].Value -eq 'build'
        }, $true))
        $workspace = $builds | Where-Object { @($_.CommandElements.Value) -contains '--workspace' }
        $workspace.Extent.Text | Should Match '--workspace\s+--exclude\s+sayflex-desktop'
        $desktop = @($builds | Where-Object {
            @($_.CommandElements.Value) -contains 'sayflex-desktop' -and
            @($_.CommandElements.Value) -notcontains '--workspace'
        })
        $desktop.Count | Should Be 1
        $args = @($desktop[0].CommandElements | ForEach-Object {
            if ($_ -is [System.Management.Automation.Language.VariableExpressionAst]) {
                '$' + $_.VariablePath.UserPath
            } elseif ($_ -is [System.Management.Automation.Language.CommandParameterAst]) {
                '-' + $_.ParameterName
            } else { $_.Value }
        })
        ($args -join ' ') | Should Be '$cargoPath build --locked --target-dir $cpuTarget --profile $cargoProfile -p sayflex-desktop'
        $copy = $ast.FindAll({ param($node)
            $node -is [System.Management.Automation.Language.CommandAst] -and
            $node.GetCommandName() -eq 'Copy-Item'
        }, $true) | Select-Object -First 1
        ($desktop[0].Extent.StartOffset -gt $workspace.Extent.EndOffset) | Should Be $true
        ($desktop[0].Extent.EndOffset -lt $copy.Extent.StartOffset) | Should Be $true
    }
}

Describe 'Screen translation release tests' {
    $publish = [System.Management.Automation.Language.Parser]::ParseFile(
        (Join-Path $PSScriptRoot '..\publish.ps1'), [ref]$null, [ref]$null)
    $fixtureNames = @(
        'screen_image_export::saved_fixture::saved_png_replaces_the_middle_label_and_preserves_both_overlapping_neighbours'
        'screen_image_export::tests::translated_export_checks_actual_placement_before_requesting_a_path'
        'screen_translation::tests::provider_failure_keeps_unpaired_numeric_rows_through_archive_and_retry'
        'screen_result_view::capitalized_overlay_preserves_case_sensitive_literals'
        'screenshot_store::tests::interrupted_checkpoint_reopens_ready_rows_and_respects_save_order'
        'screenshot_store::tests::locked_capture_stays_in_history_until_delete_can_remove_every_copy'
        'translation_failure_transition_tests::copy_uses_displayed_rows_until_queued_partial_refresh'
        'screen_result::tests::four_line_review_splits_only_the_selected_geometry_and_preserves_the_link'
    )
    $literal = $publish.Find({ param($node)
        $node -is [System.Management.Automation.Language.StringConstantExpressionAst] -and
        $node.Value -ceq $fixtureNames[0]
    }, $true)
    $guard = $literal
    while ($guard -and $guard -isnot [System.Management.Automation.Language.IfStatementAst]) {
        $guard = $guard.Parent
    }

    It 'reuses the Cargo build profile and its corresponding artifact directory in both configurations' {
        $assignments = $publish.FindAll({ param($node)
            $node -is [System.Management.Automation.Language.AssignmentStatementAst] -and
            $node.Left.Extent.Text -in @('$cargoProfile', '$artifactProfileDirectory')
        }, $true)
        $resolve = [scriptblock]::Create(($assignments.Extent.Text -join "`n"))
        foreach ($Configuration in @('Release', 'Debug')) {
            . $resolve
            $expected = if ($Configuration -eq 'Debug') { 'dev' } else { 'release' }
            $cargoProfile | Should Be $expected
            $artifactProfileDirectory | Should Be $Configuration.ToLowerInvariant()
        }
    }

    It 'runs the exact desktop tests for a normal package after its isolated build and before copying binaries' {
        $guard | Should Not BeNullOrEmpty
        $guard.Clauses[0].Item1.Extent.Text | Should Be '-not $TestNvidia'
        $assignment = $guard.Find({ param($node)
            $node -is [System.Management.Automation.Language.AssignmentStatementAst] -and
            $node.Left.Extent.Text -eq '$desktopReleaseTests'
        }, $true)
        $actualNames = @($assignment.Right.FindAll({ param($node)
            $node -is [System.Management.Automation.Language.StringConstantExpressionAst]
        }, $true) | ForEach-Object { $_.Value })
        ($actualNames -join ' ') | Should Be ($fixtureNames -join ' ')
        $cmd = $guard.Find({ param($node)
            $node -is [System.Management.Automation.Language.CommandAst] -and
            $node.CommandElements[0].Extent.Text -eq '$cargoPath'
        }, $true)
        (($cmd.CommandElements | ForEach-Object { $_.Extent.Text }) -join ' ') | Should Be (
            '$cargoPath test --locked --target-dir $cpuTarget --profile $cargoProfile -p sayflex-desktop --bin sayflex-desktop ' +
            '-- @desktopReleaseTests --exact --test-threads=1 --format pretty --color never')
        $build = $publish.Find({ param($node)
            $node -is [System.Management.Automation.Language.CommandAst] -and
            $node.Extent.Text -match '^& \$cargoPath build\b' -and
            $node.Extent.Text -match '-p sayflex-desktop$'
        }, $true)
        $copy = $publish.Find({ param($node)
            $node -is [System.Management.Automation.Language.CommandAst] -and $node.GetCommandName() -eq 'Copy-Item'
        }, $true)
        ($guard.Extent.StartOffset -gt $build.Extent.EndOffset) | Should Be $true
        ($guard.Extent.EndOffset -lt $copy.Extent.StartOffset) | Should Be $true
    }

    It 'requires a zero exit and the named success of every requested test' {
        $guard | Should Not BeNullOrEmpty
        $run = [scriptblock]::Create($guard.Extent.Text)
        $TestNvidia = $false
        $cpuTarget = $TestDrive
        $cargoProfile = 'release'
        $cargoPath = Join-Path $TestDrive 'cargo-fixture.cmd'
        $passed = @($fixtureNames | ForEach-Object { "test $_ ... ok" })

        # Print a libtest success for each filter the native command actually received.
        @(
            '@echo off'
            ':args'
            'if "%~1"=="" exit /b 1'
            'if "%~1"=="--" goto filters'
            'shift'
            'goto args'
            ':filters'
            'shift'
            'if "%~1"=="--exact" exit /b 0'
            'if "%~1"=="" exit /b 1'
            'echo test %~1 ... ok'
            'goto filters'
        ) | Set-Content -LiteralPath $cargoPath -Encoding ascii
        & $run

        $failures = @(
            @{ Output = @('running 0 tests'); Exit = 0; Expected = "test did not pass: $($fixtureNames[0])" }
            @{ Output = $passed; Exit = 101; Expected = 'exited with code 101' }
        )
        foreach ($name in $fixtureNames) {
            $remaining = @($passed -cne "test $name ... ok")
            $failures += @{
                Output = $remaining + @("test $name ... ignored", 'test unrelated ... ok')
                Exit = 0
                Expected = "test did not pass: $name"
            }
        }
        foreach ($result in $failures) {
            $outputLines = @($result.Output | ForEach-Object { "echo $_" })
            @('@echo off') + $outputLines + @('exit /b ' + $result.Exit) |
                Set-Content -LiteralPath $cargoPath -Encoding ascii
            { & $run } | Should Throw $result.Expected
        }
    }
}

# Minimal PE32+ images exercise the import table reader, including RVA mapping.
# No test executable is launched, and an unrelated matching byte string is not
# mistaken for a DLL import.
function New-DesktopPeFixture([string]$Path, [string[]]$Imports) {
    $bytes = New-Object byte[] 2048
    $stream = New-Object IO.MemoryStream(,$bytes)
    $writer = New-Object IO.BinaryWriter($stream)
    try {
        $writer.Write([uint16]0x5a4d)
        $stream.Position = 0x3c; $writer.Write([uint32]0x80)
        $stream.Position = 0x80; $writer.Write([uint32]0x4550)
        $writer.Write([uint16]0x8664); $writer.Write([uint16]1)
        $stream.Position = 0x94; $writer.Write([uint16]240)
        $stream.Position = 0x98; $writer.Write([uint16]0x20b)
        $stream.Position = 0x104; $writer.Write([uint32]16)
        $stream.Position = 0x110; $writer.Write([uint32]0x1000); $writer.Write([uint32](20 * ($Imports.Count + 1)))
        $stream.Position = 0x190; $writer.Write([uint32]1024); $writer.Write([uint32]0x1000)
        $writer.Write([uint32]1024); $writer.Write([uint32]512)
        for ($index = 0; $index -lt $Imports.Count; $index++) {
            $stream.Position = 512 + $index * 20 + 12
            $writer.Write([uint32](0x1200 + $index * 64))
            $stream.Position = 1024 + $index * 64
            $writer.Write([Text.Encoding]::ASCII.GetBytes($Imports[$index] + [char]0))
        }
        $stream.Position = 1700
        $writer.Write([Text.Encoding]::ASCII.GetBytes('DirectML.dll'))
        [IO.File]::WriteAllBytes($Path, $bytes)
    } finally { $writer.Dispose(); $stream.Dispose() }
}

Describe 'Desktop packaged PE import boundary' {
    It 'allows ordinary UI imports and ignores unreferenced strings in the executable' {
        $path = Join-Path $TestDrive 'ui.exe'
        New-DesktopPeFixture $path @('KERNEL32.dll', 'opengl32.dll')
        @(Get-DesktopInferenceImportFailures -DesktopPath $path) | Should BeNullOrEmpty
    }

    It 'rejects an actual DirectML D3D12 or ONNX Runtime import in the desktop' {
        foreach ($dependency in @('DirectML.dll', 'D3D12.dll', 'onnxruntime.dll')) {
            $path = Join-Path $TestDrive 'inference-ui.exe'
            New-DesktopPeFixture $path @('KERNEL32.dll', $dependency)
            $failures = @(Get-DesktopInferenceImportFailures -DesktopPath $path)
            $failures.Count | Should Be 1
            $failures[0] | Should Match ([regex]::Escape($dependency))
        }
    }

    It 'fails closed when a purported desktop cannot be inspected as a PE image' {
        $path = Join-Path $TestDrive 'invalid.exe'
        Set-Content -LiteralPath $path -Value 'not an executable'
        @(Get-DesktopInferenceImportFailures -DesktopPath $path).Count | Should Be 1
    }
}
