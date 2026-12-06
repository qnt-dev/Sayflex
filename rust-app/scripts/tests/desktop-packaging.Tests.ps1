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

Describe 'Visual C++ runtime staging' {
    It 'makes the selected runtime available before tests and the first staged OCR launch' {
        $publish = [System.Management.Automation.Language.Parser]::ParseFile(
            (Join-Path $PSScriptRoot '..\publish.ps1'), [ref]$null, [ref]$null)
        $buildPath = $publish.Find({ param($node)
            $node -is [System.Management.Automation.Language.AssignmentStatementAst] -and
                $node.Left.Extent.Text -ceq '$buildPath'
        }, $true)
        $toolPath = $publish.Find({ param($node)
            $node -is [System.Management.Automation.Language.AssignmentStatementAst] -and
                $node.Left.Extent.Text -ceq '$vsEnvironment.PATH'
        }, $true)
        $copy = $publish.Find({ param($node)
            $node -is [System.Management.Automation.Language.ForEachStatementAst] -and
                $node.Condition.Extent.Text -ceq '$crtFiles'
        }, $true)
        $cargoTests = $publish.Find({ param($node)
            $node -is [System.Management.Automation.Language.CommandAst] -and
                $node.Extent.Text -cmatch '^& \$cargoPath test '
        }, $true)
        $benchmark = $publish.Find({ param($node)
            $node -is [System.Management.Automation.Language.CommandAst] -and
                $node.Extent.Text -cmatch '^& \$ocrFixtureRunner '
        }, $true)
        $ocr = $publish.FindAll({ param($node)
            $node -is [System.Management.Automation.Language.CommandAst] -and
                $node.GetCommandName() -ceq 'Start-Process' -and
                $node.Extent.Text -match 'SayFlex\.Ocr\.exe'
        }, $true)

        $buildPath.Right.Extent.Text | Should Match '\$crtRoot\.FullName'
        $toolPath.Right.Extent.Text | Should Match '\$buildPath'
        ($toolPath.Extent.EndOffset -lt $cargoTests.Extent.StartOffset) | Should Be $true
        ($toolPath.Extent.EndOffset -lt $benchmark.Extent.StartOffset) | Should Be $true
        $copy.Body.Extent.Text | Should Match 'Copy-Item -LiteralPath \$source -Destination \$output'
        $ocr.Count | Should Be 2
        foreach ($launch in $ocr) {
            ($copy.Extent.EndOffset -lt $launch.Extent.StartOffset) | Should Be $true
        }
    }
}

Describe 'Screen translation release tests' {
    $publish = [System.Management.Automation.Language.Parser]::ParseFile(
        (Join-Path $PSScriptRoot '..\publish.ps1'), [ref]$null, [ref]$null)
    $desktopFixtureNames = @(
        'screen_image_export::saved_fixture::saved_png_replaces_the_middle_label_and_preserves_both_overlapping_neighbours'
        'screen_image_export::tests::translated_export_checks_actual_placement_before_requesting_a_path'
        'screen_result_view::tests::long_label_cannot_cross_a_neighbour_or_move_to_the_other_column'
        'screen_result_view::tests::a_dense_numbered_item_keeps_its_indent_when_two_lines_fit'
        'screen_result_view::tests::adjacent_missing_rows_are_placed_together_only_over_verified_ink'
        'screen_result_view::tests::a_caption_keeps_a_contaminated_graphic_mask_out_of_the_image'
        'screen_result_view::tests::dual_pair_reflows_beside_or_below_the_image_and_uses_the_same_editor'
        'screen_result_view::tests::dual_keeps_a_native_scale_document_inside_the_viewport_limit'
        'screen_result_view::tests::document_reflow_keeps_protected_artwork_inside_the_source_bounds'
        'screen_result_view::tests::failed_outline_keeps_safe_edges_around_a_nearby_translation'
        'screen_result_view::tests::selected_translation_outline_keeps_the_preceding_source_pixels'
        'screen_translation::tests::provider_failure_keeps_unpaired_numeric_rows_through_archive_and_retry'
        'screen_result_view::capitalized_overlay_preserves_case_sensitive_literals'
        'screenshot_store::tests::interrupted_checkpoint_reopens_ready_rows_and_respects_save_order'
        'screen_translation::tests::retry_of_reopened_ocr_only_capture_keeps_its_explicit_target'
        'translation_failure_transition_tests::screen_provider_unavailable_notice_is_redacted_and_localized_after_reopen'
        'translation_failure_transition_tests::screen_provider_unavailable_before_the_first_partial_is_saved'
        'screen_translation_privacy_tests::screen_translation_dispatch_is_independent_of_the_selection_shortcut'
        'screen_translation::tests::retry_rejects_the_retention_deadline_before_cleanup'
        'screenshot_store::tests::locked_capture_stays_in_history_until_delete_can_remove_every_copy'
        'translation_failure_transition_tests::copy_uses_displayed_rows_until_queued_partial_refresh'
        'translation_failure_transition_tests::screen_copy_worker_receipts_preserve_retry_and_window_ownership'
        'screen_result::tests::four_line_review_splits_only_the_selected_geometry_and_preserves_the_link'
        'screen_result::tests::splitting_and_merging_use_the_original_fragments_and_reject_other_columns'
        'screen_inpaint::tests::a_pale_seam_reclaims_upper_ink_without_erasing_a_kept_line_or_icon'
        'settings_document::settings_document_tests::startup_scrubs_companion_in_installer_language_temporary_without_recovery'
        'visualizer::indicator_animation_tests::circular_spectrum_renders_a_ring_and_extends_one_band_in_software'
    )
    $translationFixtureNames = @(
        'screen_progress_tests::mixed_screen_provider_rows_retain_each_failure_and_translate_the_tail'
        'screen_progress_tests::slow_screen_provider_gets_per_block_time_and_resumes_after_timeout_or_cancel'
        'screen_progress_tests::screen_provider_preserves_already_translated_chrome_with_its_original_block_ids'
        'screen_progress_tests::hard_screen_provider_failure_preserves_confirmed_target_language_rows'
        'compact_glossary::tests::software_abbreviation_keeps_predicate_in_neuter_when_restored'
        'compact_glossary::tests::compact_term_survives_an_unrelated_ineligible_glossary_entry'
        'screen_progress_tests::compact_glossary_sentence_keeps_program_context_for_its_neighbor'
        'compact_spanish::tests::spanish_executable_instruction_does_not_translate_run_as_a_noun'
        'compact_spanish::tests::spanish_price_emphasis_repairs_the_attested_sentence_without_changing_its_neighbors'
        'direction_tests::english_specification_table_routes_to_installed_compact_without_french_pivot'
        'compact_pivot::tests::the_first_leg_rejects_changed_values_before_starting_the_second_leg'
        'compact_pivot::tests::a_final_leg_value_mismatch_requires_text_review_and_rejects_screen_rows'
        'screen_progress_tests::automatic_compact_review_reports_missing_direct_pack_instead_of_changing_languages'
        'screen_progress_tests::automatic_game_labels_choose_english_before_provider_routing_with_or_without_russian_chrome'
        'screen_progress_tests::isolated_numeric_counter_keeps_mixed_menu_direction_and_unchanged_partial'
        'screen_progress_tests::protected_screen_literals_do_not_choose_the_source_language'
    )
    $literal = $publish.Find({ param($node)
        $node -is [System.Management.Automation.Language.StringConstantExpressionAst] -and
        $node.Value -ceq $desktopFixtureNames[0]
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

    It 'runs the exact desktop and translation worker tests for a normal package before copying binaries' {
        $guard | Should Not BeNullOrEmpty
        $guard.Clauses[0].Item1.Extent.Text | Should Be '-not $TestNvidia'
        $expectedLists = [ordered]@{
            '$desktopReleaseTests' = $desktopFixtureNames
            '$translationReleaseTests' = $translationFixtureNames
        }
        foreach ($name in $expectedLists.Keys) {
            $assignment = $guard.Find({ param($node)
                $node -is [System.Management.Automation.Language.AssignmentStatementAst] -and
                $node.Left.Extent.Text -eq $name
            }, $true)
            $assignment | Should Not BeNullOrEmpty
            $actualNames = @($assignment.Right.FindAll({ param($node)
                $node -is [System.Management.Automation.Language.StringConstantExpressionAst]
            }, $true) | ForEach-Object { $_.Value })
            ($actualNames -join ' ') | Should Be ($expectedLists[$name] -join ' ')
        }
        $cmd = $guard.Find({ param($node)
            $node -is [System.Management.Automation.Language.CommandAst] -and
            $node.CommandElements[0].Extent.Text -eq '$cargoPath'
        }, $true)
        (($cmd.CommandElements | ForEach-Object { $_.Extent.Text }) -join ' ') | Should Be (
            '$cargoPath test --locked --target-dir $cpuTarget --profile $cargoProfile -p $binary --bin $binary ' +
            '-- @testNames --exact --test-threads=1 --format pretty --color never')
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
        $fixturesByBinary = [ordered]@{
            'sayflex-desktop' = $desktopFixtureNames
            'sayflex-translation-worker' = $translationFixtureNames
        }
        $desktopPassed = @($desktopFixtureNames | ForEach-Object { "test $_ ... ok" })
        $workerPassed = @($translationFixtureNames | ForEach-Object { "test $_ ... ok" })

        $cargoArguments = @(
            '@echo off'
            'setlocal'
            'set "fixtureDirectory=%~dp0"'
            ':args'
            'if "%~1"=="" exit /b 1'
            'if "%~1"=="-p" goto package'
            'if "%~1"=="--bin" goto binary'
            'if "%~1"=="--" goto tests'
            'shift'
            'goto args'
            ':package'
            'shift'
            'set "fixtureBinary=%~1"'
            'shift'
            'goto args'
            ':binary'
            'shift'
            'if not "%~1"=="%fixtureBinary%" exit /b 1'
            'shift'
            'goto args'
            ':tests'
            'if not defined fixtureBinary exit /b 1'
        )
        # Record each actual filter for the binary that received it.
        $cargoArguments + @(
            ':filters'
            'shift'
            'if "%~1"=="--exact" exit /b 0'
            'if "%~1"=="" exit /b 1'
            'echo %~1>> "%fixtureDirectory%%fixtureBinary%-filters.txt"'
            'echo test %~1 ... ok'
            'goto filters'
        ) | Set-Content -LiteralPath $cargoPath -Encoding ascii
        & $run
        foreach ($binary in $fixturesByBinary.Keys) {
            $recorded = Get-Content -LiteralPath (Join-Path $TestDrive "$binary-filters.txt")
            ($recorded -join ' ') | Should Be ($fixturesByBinary[$binary] -join ' ')
        }

        foreach ($binary in $fixturesByBinary.Keys) {
            $names = $fixturesByBinary[$binary]
            $passed = @($names | ForEach-Object { "test $_ ... ok" })
            $failures = @(
                @{ Output = @('running 0 tests'); Exit = 0; Expected = "test did not pass: $($names[0])" }
                @{ Output = $passed; Exit = 101; Expected = 'exited with code 101' }
            )
            foreach ($name in $names) {
                $remaining = @($passed -cne "test $name ... ok")
                $failures += @{
                    Output = $remaining + @("test $name ... ignored", 'test unrelated ... ok')
                    Exit = 0
                    Expected = "test did not pass: $name"
                }
            }
            foreach ($result in $failures) {
                $desktopOutput = if ($binary -eq 'sayflex-desktop') { $result.Output } else { $desktopPassed }
                $workerOutput = if ($binary -eq 'sayflex-translation-worker') { $result.Output } else { $workerPassed }
                $desktopExit = if ($binary -eq 'sayflex-desktop') { $result.Exit } else { 0 }
                $workerExit = if ($binary -eq 'sayflex-translation-worker') { $result.Exit } else { 0 }
                $cargoArguments + @(
                    'if "%fixtureBinary%"=="sayflex-desktop" goto desktop'
                    'if "%fixtureBinary%"=="sayflex-translation-worker" goto translation'
                    'exit /b 1'
                    ':desktop'
                ) + @($desktopOutput | ForEach-Object { "echo $_" }) + @(
                    "exit /b $desktopExit"
                    ':translation'
                ) + @($workerOutput | ForEach-Object { "echo $_" }) + @("exit /b $workerExit") |
                    Set-Content -LiteralPath $cargoPath -Encoding ascii
                { & $run } | Should Throw $result.Expected
            }
        }
    }
}

# Minimal PE32+ images exercise the import table reader, including RVA mapping.
# No test executable is launched, and an unrelated matching byte string is not
# mistaken for a DLL import.
function New-DesktopPeFixture([string]$Path, [string[]]$Imports, [switch]$Guarded) {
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
        if ($Guarded) {
            $stream.Position = 0xde; $writer.Write([uint16]0x4000)
            $stream.Position = 0x158; $writer.Write([uint32]0x1100); $writer.Write([uint32]148)
            $stream.Position = 0x300; $writer.Write([uint32]148)
            $stream.Position = 0x380; $writer.Write([uint64]0x140001500L)
            $writer.Write([uint64]1); $writer.Write([uint32]0x500)
        }
        $stream.Position = 1700
        $writer.Write([Text.Encoding]::ASCII.GetBytes('DirectML.dll'))
        [IO.File]::WriteAllBytes($Path, $bytes)
    } finally { $writer.Dispose(); $stream.Dispose() }
}

Describe 'SayFlex release Control Flow Guard' {
    It 'accepts an instrumented PE32+ image with a Guard CF function table' {
        $path = Join-Path $TestDrive 'guarded.exe'
        New-DesktopPeFixture -Path $path -Imports @('KERNEL32.dll') -Guarded
        { Assert-SayFlexControlFlowGuard -Path $path } | Should Not Throw
    }

    It 'rejects a PE32+ image without the Guard CF flag' {
        $path = Join-Path $TestDrive 'unguarded.exe'
        New-DesktopPeFixture -Path $path -Imports @('KERNEL32.dll')
        { Assert-SayFlexControlFlowGuard -Path $path } | Should Throw 'Guard CF PE flag is absent'
    }

    It 'rejects a marked image with no function table' {
        $path = Join-Path $TestDrive 'no-cfg-table.exe'
        New-DesktopPeFixture -Path $path -Imports @('KERNEL32.dll') -Guarded
        $bytes = [IO.File]::ReadAllBytes($path)
        [Array]::Clear($bytes, 0x380, 8)
        [IO.File]::WriteAllBytes($path, $bytes)
        { Assert-SayFlexControlFlowGuard -Path $path } | Should Throw 'function table is absent'
    }

    It 'records an unguarded staged worker and leaves external DLLs outside the CFG check' {
        $errors = $null
        $validator = [System.Management.Automation.Language.Parser]::ParseFile(
            (Join-Path $PSScriptRoot '..\validate-release.ps1'), [ref]$null, [ref]$errors)
        $errors | Should BeNullOrEmpty
        $loops = @($validator.FindAll({ param($node)
            $node -is [System.Management.Automation.Language.ForEachStatementAst] -and
            $node.Body.Extent.Text.Contains('Assert-SayFlexControlFlowGuard')
        }, $true))
        $loops.Count | Should Be 1

        $appRoot = Join-Path $TestDrive 'cfg-payload'
        New-Item -ItemType Directory -Path $appRoot | Out-Null
        $required = @('SayFlex.exe', 'SayFlex.Ocr.exe', 'vcruntime140.dll')
        New-DesktopPeFixture -Path (Join-Path $appRoot $required[0]) -Imports @('KERNEL32.dll') -Guarded
        New-DesktopPeFixture -Path (Join-Path $appRoot $required[1]) -Imports @('KERNEL32.dll')
        Set-Content -LiteralPath (Join-Path $appRoot $required[2]) -Value 'external runtime fixture'
        $expectedVersion = 'fixture'
        $failures = New-Object System.Collections.Generic.List[string]

        & ([scriptblock]::Create($loops[0].Extent.Text))

        $cfgFailures = @($failures | Where-Object { $_ -match 'Control Flow Guard' })
        $cfgFailures.Count | Should Be 1
        $cfgFailures[0] | Should Match '^SayFlex\.Ocr\.exe is missing active Control Flow Guard'
    }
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
