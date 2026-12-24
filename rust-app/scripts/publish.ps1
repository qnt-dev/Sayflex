[CmdletBinding()]
param(
    [ValidateSet('Debug', 'Release')]
    [string]$Configuration = 'Release',
    [switch]$KeepBuildArtifacts,
    [string]$SigningThumbprint,
    [switch]$RequireSignature,
    [string]$VulkanTarget,
    [string]$InstallerCompilerVersion,
    # An isolated, explicitly unofficial local package. Normal publishing keeps
    # its clean-source gate; this mode never uploads anything.
    [switch]$TestNvidia,
    [string]$InstallerCompilerSha256,
    [string]$InstallerCompilerEngineSha256,
    [string]$InstallerCompilerInputsSha256,
    [switch]$PublicRelease,
    [string]$CudaToolkitRoot = $env:CUDA_PATH
)

$ErrorActionPreference = 'Stop'
if ($TestNvidia -and ($PublicRelease -or $RequireSignature -or -not [string]::IsNullOrWhiteSpace($SigningThumbprint))) {
    throw 'The local test package cannot use public-release mode or signing options.'
}
if ($RequireSignature -and [string]::IsNullOrWhiteSpace($SigningThumbprint)) {
    throw '-RequireSignature requires -SigningThumbprint.'
}
$rustRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
Import-Module (Join-Path $PSScriptRoot 'speech-native-build.psm1') -Force
Import-Module (Join-Path $PSScriptRoot 'release-toolchain.psm1') -Force
Import-Module (Join-Path $PSScriptRoot 'release-validation.psm1') -Force
$toolchainPins = ConvertFrom-ReleaseToolchainPins $env:SAYFLEX_TOOLCHAIN_VERSIONS
$gitCommit = (& git -C $rustRoot rev-parse HEAD).Trim()
if ($LASTEXITCODE -ne 0 -or $gitCommit -notmatch '^[0-9a-f]{40}$') {
    throw 'The release source commit could not be identified.'
}
$dirty = @(& git -C $rustRoot status --porcelain)
if ($LASTEXITCODE -ne 0 -or (-not $TestNvidia -and $dirty.Count -ne 0)) {
    throw 'A release must be built from a clean committed worktree.'
}
$sourceVersion = (
    Select-String -Path (Join-Path $rustRoot 'Cargo.toml') -Pattern '^version = "(.+)"' |
        Select-Object -First 1
).Matches[0].Groups[1].Value
if ($PublicRelease) {
    Assert-SayFlexPublicReleaseSource -RepositoryPath $rustRoot -Version $sourceVersion
}
if ($TestNvidia) {
    Import-Module (Join-Path $PSScriptRoot 'test-nvidia-packaging.psm1') -Force
    $sourceSnapshot = Get-TestNvidiaSourceSnapshot -RepositoryPath $rustRoot
}

$outputRelative = if ($TestNvidia) { 'dist\test-nvidia\app' } else { 'dist\app' }
$output = [System.IO.Path]::GetFullPath((Join-Path $rustRoot $outputRelative))
$artifactProfileDirectory = $Configuration.ToLowerInvariant()
$cargoProfile = if ($Configuration -eq 'Debug') { 'dev' } else { 'release' }
$cpuTargetRelative = if ($TestNvidia) { 'target' } else { 'target\publish-cpu' }
$cudaTargetRelative = if ($TestNvidia) { 'target' } else { 'target\publish-cuda' }
$cpuTarget = [System.IO.Path]::GetFullPath((Join-Path $rustRoot $cpuTargetRelative))
$cudaTarget = [System.IO.Path]::GetFullPath((Join-Path $rustRoot $cudaTargetRelative))
# whisper.cpp builds its Vulkan shader generator as a deeply nested CMake project.
# Keep this target deliberately short so MSBuild stays below MAX_PATH on Windows.
$vulkanTarget = [System.IO.Path]::GetFullPath(
    $(if ([string]::IsNullOrWhiteSpace($VulkanTarget)) {
        $workspaceDrive = [System.IO.Path]::GetPathRoot($rustRoot)
        $shortTarget = if ($TestNvidia) { 'sf-build\nt' } else { 'sf-build\v' }
        Join-Path $workspaceDrive $shortTarget
    } else { $VulkanTarget })
)
$compatTarget = [System.IO.Path]::GetFullPath((Join-Path $rustRoot 'target\publish-cpu-compat'))
$temporaryTargets = @($cpuTarget, $cudaTarget, $vulkanTarget, $compatTarget)
$cudaArchitectures = '75-virtual;80-virtual;86-real;89-real;120a-real;121a-real'

function Assert-WorkspaceChild([string]$Path) {
    if (-not $Path.StartsWith(
        $rustRoot + [System.IO.Path]::DirectorySeparatorChar,
        [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "Refusing to modify a path outside the Rust workspace: $Path"
    }
}

function Assert-OwnedBuildTarget([string]$Path) {
    $resolved = [System.IO.Path]::GetFullPath($Path)
    if (-not ($temporaryTargets | Where-Object {
        $resolved.Equals($_, [System.StringComparison]::OrdinalIgnoreCase)
    })) {
        throw "Refusing to modify an unowned build target: $resolved"
    }
}

Assert-WorkspaceChild $output
foreach ($target in $temporaryTargets) {
    Assert-OwnedBuildTarget $target
}

$cargo = Get-Command cargo -ErrorAction SilentlyContinue
if (-not $cargo) {
    $candidate = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
    if (Test-Path -LiteralPath $candidate) {
        $cargo = Get-Item -LiteralPath $candidate
    }
}
if (-not $cargo) {
    throw 'Rust cargo was not found.'
}
$cargoPath = if ($cargo.Source) {
    $cargo.Source
} elseif ($cargo.FullName) {
    $cargo.FullName
} else {
    throw 'The resolved cargo command does not expose an executable path.'
}

$vswhere = 'C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe'
$defaultVsInstance = if (-not $env:SAYFLEX_VS_INSTALLATION -and (Test-Path -LiteralPath $vswhere)) {
    & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 `
        -property installationPath
}
$visualStudioInstance = Resolve-ReleaseToolPath 'Visual Studio C++ Build Tools' $env:SAYFLEX_VS_INSTALLATION `
    @([string]$defaultVsInstance) @('Common7\Tools\VsDevCmd.bat')
$vsEnvironment = Get-ReleaseVisualStudioEnvironment $visualStudioInstance
$msvcCompiler = Get-Item -LiteralPath (Join-Path $vsEnvironment.VCToolsInstallDir 'bin\Hostx64\x64\cl.exe')
$ninja = Resolve-ReleaseToolPath Ninja $env:SAYFLEX_NINJA @(
    (Join-Path $visualStudioInstance 'Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja\ninja.exe')
)
$configuredCMake = @(
    [Environment]::GetEnvironmentVariable('CMAKE_x86_64-pc-windows-msvc')
    $env:CMAKE_x86_64_pc_windows_msvc
    $env:HOST_CMAKE
    $env:CMAKE
) | Where-Object { $_ } | Select-Object -First 1
if ($configuredCMake -and -not ([IO.Path]::IsPathRooted($configuredCMake))) {
    $configuredCommand = Get-Command $configuredCMake -CommandType Application -ErrorAction SilentlyContinue
    if ($configuredCommand) { $configuredCMake = $configuredCommand.Source }
}
$cmake = Resolve-ReleaseToolPath CMake $configuredCMake @(
    'C:\Program Files\CMake\bin\cmake.exe'
    (Get-Command cmake.exe -CommandType Application -ErrorAction SilentlyContinue).Source
    (Join-Path $visualStudioInstance 'Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe')
)
$libclang = Resolve-ReleaseToolPath 'LLVM libclang' $env:LIBCLANG_PATH @('C:\Program Files\LLVM\bin') @('libclang.dll')
$cudaToolkit = Resolve-ReleaseCudaToolkit -ExplicitPath $CudaToolkitRoot -RequireCompiler
$cudaRoot = $cudaToolkit.Root
$nvcc = $cudaToolkit.CompilerPath

$defaultVulkan = if (-not $env:VULKAN_SDK) {
    Get-ChildItem 'C:\VulkanSDK' -Directory -ErrorAction SilentlyContinue |
        Sort-Object Name -Descending |
        Select-Object -ExpandProperty FullName
}
$vulkanRoot = Resolve-ReleaseToolPath 'Vulkan SDK' $env:VULKAN_SDK $defaultVulkan @('Lib\vulkan-1.lib', 'Bin\glslc.exe')

# Only numbered versions: Build Tools also ship a "v143" directory here.
$crtRoot = Get-ChildItem -LiteralPath (Join-Path $visualStudioInstance 'VC\Redist\MSVC') -Directory |
    Where-Object { $_.Name -match '^\d+(\.\d+){1,3}$' -and (-not $toolchainPins.vc_redist -or $_.Name -ceq $toolchainPins.vc_redist) } |
    Sort-Object { [version]$_.Name } -Descending |
    ForEach-Object { Get-ChildItem -LiteralPath (Join-Path $_.FullName 'x64') -Directory -Filter 'Microsoft.VC14*.CRT' -ErrorAction SilentlyContinue } |
    Select-Object -First 1
if (-not $crtRoot) {
    throw "Visual C++ x64 redistributable files were not found for the selected instance and version '$($toolchainPins.vc_redist)'."
}

$crtFiles = foreach ($dll in 'vcruntime140.dll', 'vcruntime140_1.dll', 'msvcp140.dll', 'msvcp140_1.dll') {
    $source = Join-Path $crtRoot.FullName $dll
    if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {
        throw "The Visual C++ runtime is incomplete: $source is missing."
    }
    $source
}

$cudaCompilerVersion = Get-ReleaseToolVersionOutput $nvcc
$cudaVersionFile = Join-Path $cudaRoot 'version.json'
$cudaVersion = if (Test-Path -LiteralPath $cudaVersionFile -PathType Leaf) {
    (Get-Content -LiteralPath $cudaVersionFile -Raw | ConvertFrom-Json).cuda.version
} else { $cudaCompilerVersion }
$rustc = Resolve-ReleaseRustCompiler -CargoPath $cargoPath -Workspace $rustRoot
Push-Location $rustRoot
try {
    $toolchain = [ordered]@{
        rustc = Get-ReleaseToolVersionOutput $rustc
        cargo = Get-ReleaseToolVersionOutput $cargoPath
        msvc = $vsEnvironment.VCToolsVersion
        msvc_compiler = $msvcCompiler.VersionInfo.ProductVersion
        windows_sdk = $vsEnvironment.WindowsSDKVersion.TrimEnd('\')
        vc_redist = $crtRoot.Parent.Parent.Name
        cuda = [string]$cudaVersion
        cuda_compiler = $cudaCompilerVersion
        vulkan_shader_tools = Get-ReleaseToolVersionOutput (Join-Path $vulkanRoot 'Bin\glslc.exe')
        cmake = (Get-Item -LiteralPath $cmake).VersionInfo.ProductVersion
        llvm = (Get-Item -LiteralPath (Join-Path $libclang 'libclang.dll')).VersionInfo.ProductVersion
        ninja = Get-ReleaseToolVersionOutput $ninja
    }
} finally {
    Pop-Location
}
if ($InstallerCompilerVersion) { $toolchain.inno_setup = $InstallerCompilerVersion }
if ($InstallerCompilerSha256) { $toolchain.inno_setup_sha256 = $InstallerCompilerSha256 }
if ($InstallerCompilerEngineSha256) { $toolchain.inno_setup_engine_sha256 = $InstallerCompilerEngineSha256 }
if ($InstallerCompilerInputsSha256) { $toolchain.inno_setup_inputs_sha256 = $InstallerCompilerInputsSha256 }
Assert-ReleaseToolchainPins $toolchainPins $toolchain
if (-not $TestNvidia) {
    $previousPolicyRustc = $env:RUSTC
    Push-Location $rustRoot
    try {
        $env:RUSTC = $rustc
        & $cargoPath deny --locked check
        if ($LASTEXITCODE -ne 0) { throw 'Release dependency policy check failed.' }
    } finally {
        $env:RUSTC = $previousPolicyRustc
        Pop-Location
    }
}

# Publish shares the build and staging directories. Acquire the lock before either can change.
$publishMutex = Enter-SayFlexPublishLock

$previousToolEnvironment = @{}
$previousCudaArchitectures = $env:CMAKE_CUDA_ARCHITECTURES
$previousBuildCommit = $env:SAYFLEX_BUILD_COMMIT
$previousOcrBundle = $env:SAYFLEX_OCR_BUNDLE
$previousRequireSimd = $env:FXTRANSLATE_REQUIRE_SIMD
$previousNativeCReleaseFlags = $env:CMAKE_C_FLAGS_RELEASE
$previousNativeCxxReleaseFlags = $env:CMAKE_CXX_FLAGS_RELEASE
$previousEncodedRustFlags = $env:CARGO_ENCODED_RUSTFLAGS
$previousGgml = @{}
$previousCudaRuntimeLibrary = $env:CMAKE_CUDA_RUNTIME_LIBRARY
$publishSucceeded = $false
$stagingStarted = $false
$cargoMessagesPath = Join-Path (Split-Path -Parent $output) ('.speech-build-' + [guid]::NewGuid().ToString('N') + '.jsonl')
$cargoJson = '--message-format=json,json-render-diagnostics'

try {
    # Use one x64 developer environment for Cargo and all native backends.
    # Exclude Git's GNU linker and put the selected CMake ahead of VS's copy.
    # Tests and the OCR benchmark run outside the staging directory.
    $buildPath = @($crtRoot.FullName, (Split-Path -Parent $cmake), (Split-Path -Parent $ninja), $libclang)
    $buildPath += $vsEnvironment.PATH -split ';' |
        Where-Object { $_ -and $_ -notmatch '\\Git\\usr\\bin' -and $_ -notmatch '\\Git\\bin$' }
    $vsEnvironment.PATH = $buildPath -join ';'
    $vsEnvironment.RUSTC = $rustc
    $vsEnvironment.LIBCLANG_PATH = $libclang
    $vsEnvironment.CMAKE = $cmake
    $vsEnvironment['CMAKE_x86_64-pc-windows-msvc'] = $cmake
    $vsEnvironment.CMAKE_GENERATOR_INSTANCE = $visualStudioInstance
    $vsEnvironment.CUDA_PATH = $cudaRoot
    # The Visual Studio generator reads this MSBuild property instead of CUDACXX.
    $vsEnvironment.CudaToolkitDir = $cudaRoot
    $vsEnvironment.VULKAN_SDK = $vulkanRoot
    $vsEnvironment.CUDACXX = $nvcc
    if (-not $TestNvidia) {
        # Standard packaging uses fresh private Cargo targets. Leave the local
        # test channel's shared development targets as they are.
        $vsEnvironment['CMAKE_PROJECT_whisper.cpp_INCLUDE_BEFORE'] =
            Join-Path $PSScriptRoot 'whisper-source-paths.cmake'
    }
    foreach ($name in $vsEnvironment.Keys) {
        $previousValue = [Environment]::GetEnvironmentVariable($name)
        if ($previousValue -ceq $vsEnvironment[$name]) { continue }
        $previousToolEnvironment[$name] = $previousValue
        [Environment]::SetEnvironmentVariable($name, $vsEnvironment[$name])
    }
    $env:SAYFLEX_BUILD_COMMIT = $gitCommit
    $separator = [char]0x1f
    $rustFlags = @(
        if ($previousEncodedRustFlags) { $previousEncodedRustFlags -split $separator }
        elseif ($env:RUSTFLAGS) { $env:RUSTFLAGS.Trim() -split '\s+' }
    )
    $rustFlags += @('-Ccontrol-flow-guard=y', '-Clink-arg=/PDBALTPATH:%_PDB%')
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
    $sourcePaths = @(
        @{ Path = $env:USERPROFILE; Replacement = '/build-user' }
        @{ Path = (Split-Path -Parent $rustRoot); Replacement = '/sayflex' }
        @{ Path = [IO.Path]::GetFullPath($cargoHome); Replacement = '/cargo' }
        @{ Path = $vulkanTarget; Replacement = '/vulkan-build' }
    )
    foreach ($entry in $sourcePaths) {
        $prefix = $entry.Path
        if (!$prefix) { continue }
        $alternatePrefix = $prefix.Replace('\','/')
        $rustFlags += "--remap-path-prefix=$prefix=$($entry.Replacement)"
        if ($alternatePrefix -cne $prefix) {
            $rustFlags += "--remap-path-prefix=$alternatePrefix=$($entry.Replacement)"
        }
    }
    $env:CARGO_ENCODED_RUSTFLAGS = $rustFlags -join $separator
    # The compact translator's int8 SIMD kernel must be compiled in. Without
    # this, a C++ build failure silently shipped the ~8x slower scalar kernel.
    $env:FXTRANSLATE_REQUIRE_SIMD = '1'
    # cmake-rs 0.1.58 replaces MSVC's Release flags when the generator is
    # implicit, dropping /O2. Pin native optimization for whisper/ggml too;
    # Cargo's --release optimizes Rust but cannot repair these CMake flags.
    $env:CMAKE_C_FLAGS_RELEASE = Get-SpeechNativeReleaseCompilerFlags
    $env:CMAKE_CXX_FLAGS_RELEASE = $env:CMAKE_C_FLAGS_RELEASE
    # whisper-rs-sys passes GGML_* variables to CMake. GGML_NATIVE detected the
    # build machine's instructions, so a build host with AVX-512 shipped
    # AVX-512. Pin the x86-64-v3 level (AVX2, FMA, F16C, BMI2) instead; the
    # compatibility CPU worker below covers older processors.
    $ggmlLevel = [ordered]@{
        GGML_NATIVE = 'OFF'; GGML_AVX512 = 'OFF'; GGML_AVX2 = 'ON'; GGML_AVX = 'ON'
        GGML_FMA = 'ON'; GGML_F16C = 'ON'; GGML_BMI2 = 'ON'; GGML_SSE42 = 'ON'
    }
    foreach ($name in $ggmlLevel.Keys) {
        $previousGgml[$name] = [Environment]::GetEnvironmentVariable($name)
        [Environment]::SetEnvironmentVariable($name, $ggmlLevel[$name])
    }
    $stagingStarted = $true
    New-Item -ItemType Directory -Force -Path $output | Out-Null
    Get-ChildItem -LiteralPath $output -Force -ErrorAction SilentlyContinue |
        Remove-Item -Recurse -Force
    if (-not $TestNvidia) {
        foreach ($target in $temporaryTargets) {
            if (Test-Path -LiteralPath $target) {
                Assert-OwnedBuildTarget $target
                Remove-Item -LiteralPath $target -Recurse -Force
            }
        }
    }
    if ($TestNvidia) {
        # This must precede every executable probe, including OCR staging.
        Set-Content -LiteralPath (Join-Path $output 'sayflex-test-channel') -Value 'test-nvidia' -Encoding ascii
        @'
SayFlex Test - local NVIDIA runtime experiment

This is an unsigned, unofficial local test build, not a public release.
Install: %LOCALAPPDATA%\Programs\SayFlex-Test-Nvidia
Separate settings, history, models and runtimes: %LOCALAPPDATA%\SayFlex-Test-Nvidia
The normal SayFlex installation and data are not imported or modified.
Windows autostart is disabled for this build. Launch it from SayFlex Test.

The CUDA speech worker links the NVIDIA CUDA runtime dynamically. No NVIDIA
file is bundled: cudart and cuBLAS are downloaded from NVIDIA only after your
explicit action in the test app.
CPU/Vulkan speech and translation remain available without that download.
This build is for local functional testing and is not approved by SignPath Foundation.

Uninstall only "SayFlex Test" in Windows Settings > Apps. Its private data
is retained. To remove it as well, close SayFlex Test and manually delete
only %LOCALAPPDATA%\SayFlex-Test-Nvidia. Do not delete %LOCALAPPDATA%\SayFlex.
'@ | Set-Content -LiteralPath (Join-Path $output 'TEST-BUILD-README.txt') -Encoding utf8
    }

    Push-Location $rustRoot
    try {
        & $cargoPath build --locked --target-dir $cpuTarget --profile $cargoProfile --workspace --exclude sayflex-desktop $cargoJson > $cargoMessagesPath
        if ($LASTEXITCODE -ne 0) { throw 'The Rust workspace build failed.' }
        Assert-SpeechNativeBuild -CargoMessagesPath $cargoMessagesPath -Backend cpu `
            -MsvcCompiler $msvcCompiler.FullName

        # The workspace enables PP-OCR for the OCR worker. Cargo unifies that
        # dependency feature into desktop too, unnecessarily linking ONNX and
        # DirectML into the UI. Build desktop separately before staging, retaining
        # the full-featured worker executables produced by the workspace build.
        & $cargoPath build --locked --target-dir $cpuTarget --profile $cargoProfile -p sayflex-desktop
        if ($LASTEXITCODE -ne 0) { throw 'The isolated desktop build failed.' }

        if (-not $TestNvidia) {
            $desktopReleaseTests = @(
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
            $translationReleaseTests = @(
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
            $releaseTestsByBinary = [ordered]@{
                'sayflex-desktop' = $desktopReleaseTests
                'sayflex-translation-worker' = $translationReleaseTests
            }
            foreach ($binary in $releaseTestsByBinary.Keys) {
                $testNames = $releaseTestsByBinary[$binary]
                $testReport = @(& $cargoPath test --locked --target-dir $cpuTarget --profile $cargoProfile `
                    -p $binary --bin $binary -- @testNames --exact --test-threads=1 --format pretty --color never)
                $testExitCode = $LASTEXITCODE
                $testReport | ForEach-Object { Write-Host $_ }
                if ($testExitCode -ne 0) { throw "The $binary release tests exited with code $testExitCode." }
                # Libtest can succeed when one of several exact filters matches nothing.
                foreach ($testName in $testNames) {
                    if ($testReport -cnotcontains "test $testName ... ok") {
                        throw "The $binary release test did not pass: $testName"
                    }
                }
            }
        }

        $binaryMap = [ordered]@{
            'sayflex-speech-worker.exe' = 'SayFlex.Speech.Cpu.exe'
            'sayflex-desktop.exe' = 'SayFlex.exe'
            'sayflex-input-host.exe' = 'SayFlex.InputHost.exe'
            'sayflex-translation-worker.exe' = 'SayFlex.Translation.exe'
            'sayflex-ocr-worker.exe' = 'SayFlex.Ocr.exe'
        }
        foreach ($sourceName in $binaryMap.Keys) {
            Copy-Item -LiteralPath (Join-Path $cpuTarget "$artifactProfileDirectory\$sourceName") `
                -Destination (Join-Path $output $binaryMap[$sourceName])
        }
        # Symbols stay beside the payload, never inside it: panic logs record
        # module offsets, and these PDBs from the same build resolve them.
        $symbolsRelative = if ($TestNvidia) { 'dist\test-nvidia\symbols' } else { 'dist\symbols' }
        $symbolsOutput = [System.IO.Path]::GetFullPath((Join-Path $rustRoot $symbolsRelative))
        New-Item -ItemType Directory -Force -Path $symbolsOutput | Out-Null
        Get-ChildItem -LiteralPath $symbolsOutput -Force -ErrorAction SilentlyContinue |
            Remove-Item -Recurse -Force
        foreach ($sourceName in $binaryMap.Keys) {
            $pdb = Join-Path $cpuTarget ("$artifactProfileDirectory\" + ($sourceName -replace '-', '_' -replace '\.exe$', '.pdb'))
            if (Test-Path -LiteralPath $pdb -PathType Leaf) {
                Copy-Item -LiteralPath $pdb -Destination $symbolsOutput
                Assert-SayFlexDebugSymbols -ExecutablePath (Join-Path $output $binaryMap[$sourceName]) `
                    -PdbPath (Join-Path $symbolsOutput ([IO.Path]::GetFileName($pdb)))
            } elseif (-not $TestNvidia -and $Configuration -eq 'Release') {
                throw "Missing debug symbols for $sourceName from the staged build."
            }
        }

        # Supply the selected app-local runtime before starting the staged worker.
        foreach ($source in $crtFiles) {
            Copy-Item -LiteralPath $source -Destination $output
        }

        $env:SAYFLEX_OCR_BUNDLE = Join-Path $output `
            'ocr-models\screen-ocr-ppocrv5-mobile-v3.9.2'
        # Run the installer as its own process. Called inline, its progress on
        # stderr went through PowerShell's error stream under
        # ErrorActionPreference=Stop, and when this script's output was
        # redirected the call was cut short mid-download while $LASTEXITCODE
        # still held cargo's 0 (2026-10-03). Its log stays outside the payload.
        $ocrLog = [System.IO.Path]::GetTempFileName()
        $ocrInstall = Start-Process -FilePath (Join-Path $output 'SayFlex.Ocr.exe') `
            -ArgumentList '--install-models' -NoNewWindow -Wait -PassThru `
            -RedirectStandardError $ocrLog
        if ($ocrInstall.ExitCode -ne 0) {
            throw "The verified OCR model bundle could not be staged: $(Get-Content -LiteralPath $ocrLog -Tail 3)"
        }
        Remove-Item -LiteralPath $ocrLog -Force -ErrorAction SilentlyContinue
        # The exit code alone is not proof; bundle.verified.json is written only
        # after every file of the bundle is verified.
        if (-not (Test-Path -LiteralPath (Join-Path $env:SAYFLEX_OCR_BUNDLE 'bundle.verified.json'))) {
            throw 'The OCR model bundle was not staged completely.'
        }
        # Inno Setup keeps file times to two seconds. The receipt records exact
        # times, so the installed bundle never matched it and SayFlex rewrote
        # the receipt inside its own installation. Round the times down to two
        # seconds now and verify again, so the receipt matches what is installed.
        Get-ChildItem -LiteralPath $env:SAYFLEX_OCR_BUNDLE -File -Recurse |
            Where-Object Name -ne 'bundle.verified.json' |
            ForEach-Object {
                $ticks = $_.LastWriteTimeUtc.Ticks
                $_.LastWriteTimeUtc = [DateTime]::new($ticks - ($ticks % 20000000), [DateTimeKind]::Utc)
            }
        $ocrLog = [System.IO.Path]::GetTempFileName()
        $ocrInstall = Start-Process -FilePath (Join-Path $output 'SayFlex.Ocr.exe') `
            -ArgumentList '--install-models' -NoNewWindow -Wait -PassThru `
            -RedirectStandardError $ocrLog
        if ($ocrInstall.ExitCode -ne 0) {
            throw "The OCR model bundle could not be verified again: $(Get-Content -LiteralPath $ocrLog -Tail 3)"
        }
        Remove-Item -LiteralPath $ocrLog -Force -ErrorAction SilentlyContinue

        if (-not $TestNvidia) {
            $ocrFixtureRunner = Join-Path $cpuTarget "$artifactProfileDirectory\sayflex-ocr-benchmark.exe"
            $ocrFixtureReceipt = Join-Path $symbolsOutput 'ocr-fixture-quality.jsonl'
            & $ocrFixtureRunner --check-shipped-fixtures `
                --manifest (Join-Path $rustRoot 'tests\fixtures\ocr-screen\manifest.json') `
                --output-jsonl $ocrFixtureReceipt `
                --ocr-worker (Join-Path $output 'SayFlex.Ocr.exe') `
                --ocr-bundle $env:SAYFLEX_OCR_BUNDLE
            if ($LASTEXITCODE -ne 0) {
                throw "The shipped OCR did not pass the text and geometry fixtures. Receipt: $ocrFixtureReceipt"
            }
        }

        # Silero VAD (MIT) keeps silence and noise from becoming text. It is
        # pinned by revision and SHA-256, cached outside the wiped targets,
        # and verified again by the speech workers before they load it.
        $vadFile = 'ggml-silero-v6.2.0.bin'
        $vadSha256 = '2aa269b785eeb53a82983a20501ddf7c1d9c48e33ab63a41391ac6c9f7fb6987'
        $vadUrl = 'https://huggingface.co/ggml-org/whisper-vad/resolve/' +
            "9ffd54a1e1ee413ddf265af9913beaf518d1639b/$vadFile"
        $vadCache = Join-Path $rustRoot "target\speech-vad\$vadFile"
        $vadCached = (Test-Path -LiteralPath $vadCache) -and
            (Get-FileHash -LiteralPath $vadCache -Algorithm SHA256).Hash.ToLowerInvariant() -eq $vadSha256
        if (-not $vadCached) {
            New-Item -ItemType Directory -Force -Path (Split-Path -Parent $vadCache) | Out-Null
            $vadDownload = "$vadCache.download"
            Invoke-WebRequest -Uri $vadUrl -OutFile $vadDownload -UseBasicParsing
            $vadActual = (Get-FileHash -LiteralPath $vadDownload -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($vadActual -ne $vadSha256) {
                Remove-Item -LiteralPath $vadDownload -Force
                throw "The Silero VAD model does not match its pinned SHA-256 ($vadActual)."
            }
            Move-Item -LiteralPath $vadDownload -Destination $vadCache -Force
        }
        $vadOutput = Join-Path $output 'speech-vad'
        New-Item -ItemType Directory -Force -Path $vadOutput | Out-Null
        Copy-Item -LiteralPath $vadCache -Destination (Join-Path $vadOutput $vadFile)

        # SayFlex.exe links Slint under GPL-3.0-only; the workers are MIT.
        # One file carries both texts and where the source code is.
        $licenseText = @(
            "SayFlex is free software. Source code: https://github.com/qnt-dev/Sayflex/tree/$gitCommit"
            ''
            'SayFlex.exe, the user interface, is licensed under the GNU General Public'
            'License version 3 (GPL-3.0-only), because it is built with Slint under that'
            'license. The other programs (SayFlex.InputHost.exe, SayFlex.Speech.*.exe,'
            'SayFlex.Translation.exe, SayFlex.Ocr.exe) are licensed'
            'under the MIT License. Third-party components are listed in'
            'THIRD_PARTY_NOTICES.md.'
            ''
            '=============================================================================='
            ''
            (Get-Content -LiteralPath (Join-Path $rustRoot 'apps\desktop\LICENSE') -Raw).TrimEnd()
            ''
            '=============================================================================='
            ''
            (Get-Content -LiteralPath (Join-Path $rustRoot '..\LICENSE') -Raw).TrimEnd()
        ) -join "`r`n"
        [System.IO.File]::WriteAllText((Join-Path $output 'LICENSE.txt'), $licenseText + "`r`n",
            [System.Text.UTF8Encoding]::new($false))
        foreach ($document in @('SECURITY.md', 'PRIVACY.md')) {
            Copy-Item -LiteralPath (Join-Path $rustRoot $document) `
                -Destination (Join-Path $output $document)
        }
        & (Join-Path $PSScriptRoot 'generate-third-party-notices.ps1') `
            -OutputPath (Join-Path $output 'THIRD_PARTY_NOTICES.md') -TestNvidia:$TestNvidia

        $env:CMAKE_CUDA_ARCHITECTURES = $cudaArchitectures
        # cargo hands its job count to whisper.cpp's CMake build as --parallel.
        # At 24 jobs, two dozen nvcc processes compile ggml's heaviest kernels
        # for six GPU architectures at once; on 2026-10-03 one of them (mmvq.cu)
        # exited 1 without a diagnostic. Eight is enough to keep the GPU build
        # short without that pressure.
        $cudaJobs = [Math]::Max(1, [Math]::Min(8, [Environment]::ProcessorCount))
        # Link the CUDA runtime dynamically: the installer then carries no
        # NVIDIA code, and cudart64_13.dll comes with the opt-in download.
        # The worker's build script makes the import libraries that this
        # needs since CUDA 13 (apps/speech-worker/cuda_import.rs).
        $env:CMAKE_CUDA_RUNTIME_LIBRARY = 'Shared'
        & $cargoPath build --locked --target-dir $cudaTarget --profile $cargoProfile `
            --jobs $cudaJobs -p sayflex-speech-worker --features cuda $cargoJson > $cargoMessagesPath
        if ($LASTEXITCODE -ne 0) { throw 'The CUDA speech worker build failed.' }
        Assert-SpeechNativeBuild -CargoMessagesPath $cargoMessagesPath -Backend cuda `
            -MsvcCompiler $msvcCompiler.FullName -CudaArchitectures $cudaArchitectures -CudaCompiler $nvcc
        $env:CMAKE_CUDA_RUNTIME_LIBRARY = $previousCudaRuntimeLibrary
        Copy-Item -LiteralPath (Join-Path $cudaTarget "$artifactProfileDirectory\sayflex-speech-worker.exe") `
            -Destination (Join-Path $output 'SayFlex.Speech.Cuda.exe')

        # whisper.cpp's nested Vulkan shader generator exceeds MSBuild's legacy
        # path/tracking constraints. Build this backend with the selected Ninja.
        $vulkanBuildCommand = @(
            'set "CMAKE_GENERATOR=Ninja"'
            "set `"CMAKE_MAKE_PROGRAM=$ninja`""
            'set "CMAKE_GENERATOR_INSTANCE="'
            "`"$cargoPath`" build --locked --target-dir `"$vulkanTarget`" --profile $cargoProfile -p sayflex-speech-worker --features vulkan $cargoJson"
        ) -join ' && '
        & $env:ComSpec /d /s /c $vulkanBuildCommand > $cargoMessagesPath
        if ($LASTEXITCODE -ne 0) { throw 'The Vulkan speech worker build failed.' }
        Assert-SpeechNativeBuild -CargoMessagesPath $cargoMessagesPath -Backend vulkan `
            -MsvcCompiler $msvcCompiler.FullName
        Copy-Item -LiteralPath (Join-Path $vulkanTarget "$artifactProfileDirectory\sayflex-speech-worker.exe") `
            -Destination (Join-Path $output 'SayFlex.Speech.Vulkan.exe')

        # Processors without AVX2 (before 2013, and many later Pentium, Celeron
        # and Atom models) get a CPU worker built for SSE4.2. The desktop picks
        # it by CPUID. Its own target directory keeps the AVX2 build cached.
        foreach ($name in @('GGML_AVX2', 'GGML_AVX', 'GGML_FMA', 'GGML_F16C', 'GGML_BMI2')) {
            [Environment]::SetEnvironmentVariable($name, 'OFF')
        }
        & $cargoPath build --locked --target-dir $compatTarget --profile $cargoProfile `
            -p sayflex-speech-worker --features cpu-compat $cargoJson > $cargoMessagesPath
        if ($LASTEXITCODE -ne 0) { throw 'The compatibility CPU speech worker build failed.' }
        Assert-SpeechNativeBuild -CargoMessagesPath $cargoMessagesPath -Backend cpu-compat `
            -MsvcCompiler $msvcCompiler.FullName
        foreach ($name in $ggmlLevel.Keys) {
            [Environment]::SetEnvironmentVariable($name, $ggmlLevel[$name])
        }
        Copy-Item -LiteralPath (Join-Path $compatTarget "$artifactProfileDirectory\sayflex-speech-worker.exe") `
            -Destination (Join-Path $output 'SayFlex.Speech.CpuCompat.exe')

        foreach ($backend in @(
            @{ Name = 'speech-cuda'; Target = $cudaTarget; Executable = 'SayFlex.Speech.Cuda.exe' }
            @{ Name = 'speech-vulkan'; Target = $vulkanTarget; Executable = 'SayFlex.Speech.Vulkan.exe' }
            @{ Name = 'speech-cpu-compat'; Target = $compatTarget; Executable = 'SayFlex.Speech.CpuCompat.exe' }
        )) {
            $pdb = Join-Path $backend.Target "$artifactProfileDirectory\sayflex_speech_worker.pdb"
            if (Test-Path -LiteralPath $pdb -PathType Leaf) {
                $destination = Join-Path $symbolsOutput $backend.Name
                New-Item -ItemType Directory -Force -Path $destination | Out-Null
                Copy-Item -LiteralPath $pdb -Destination $destination
                Assert-SayFlexDebugSymbols -ExecutablePath (Join-Path $output $backend.Executable) `
                    -PdbPath (Join-Path $destination ([IO.Path]::GetFileName($pdb)))
            } elseif ($Configuration -eq 'Release') {
                throw "Missing $($backend.Name) debug symbols from the staged build."
            }
        }

        # No NVIDIA file ships in any installer. The CUDA worker links the CUDA
        # runtime dynamically; cudart64_13.dll and cuBLAS are downloaded from
        # NVIDIA inside the app, only after the user accepts the NVIDIA EULA.

        $executables = Get-ChildItem -LiteralPath $output -Filter '*.exe' -File |
            Select-Object -ExpandProperty FullName
        foreach ($executable in $executables) {
            Assert-SayFlexControlFlowGuard -Path $executable
        }
        if (-not [string]::IsNullOrWhiteSpace($SigningThumbprint)) {
            & (Join-Path $PSScriptRoot 'sign-artifacts.ps1') `
                -Path $executables `
                -CertificateThumbprint $SigningThumbprint
            if ($LASTEXITCODE -ne 0) { throw 'Executable signing failed.' }
        }

        $manifest = [ordered]@{
            schema_version = 1
            selection_order = @('cuda', 'vulkan', 'cpu')
            backends = @(
                [ordered]@{
                    id = 'cuda'
                    executable = 'SayFlex.Speech.Cuda.exe'
                    probe = 'whisper_model_warmup'
                    cuda_architectures = $cudaArchitectures.Split(';')
                    runtime_directory = 'external-managed-runtime'
                    runtime_bundled = $false
                },
                [ordered]@{
                    id = 'vulkan'
                    executable = 'SayFlex.Speech.Vulkan.exe'
                    probe = 'whisper_model_warmup'
                },
                [ordered]@{
                    id = 'cpu'
                    executable = 'SayFlex.Speech.Cpu.exe'
                    probe = 'whisper_model_warmup'
                }
            )
        }
        $manifest | ConvertTo-Json -Depth 8 |
            Set-Content -LiteralPath (Join-Path $output 'speech-backends.json') -Encoding utf8

        # Bind the staged payload to its exact source and dependency graph.
        # This manifest intentionally does not hash itself.
        $desktopPath = Join-Path $output 'SayFlex.exe'
        $protocolOutput = [System.IO.Path]::GetTempFileName()
        try {
            $probe = Start-Process -FilePath $desktopPath -ArgumentList '--protocol-version' `
                -NoNewWindow -PassThru -RedirectStandardOutput $protocolOutput
            $null = $probe.Handle
            if (-not $probe.WaitForExit(20000)) {
                $probe.Kill()
                throw 'The built desktop did not report its protocol version.'
            }
            $protocolVersion = "$(Get-Content -LiteralPath $protocolOutput -Raw)".Trim()
            if ($probe.ExitCode -ne 0 -or $protocolVersion -notmatch '^\d+$') {
                throw "The built desktop reported an invalid protocol version: '$protocolVersion'."
            }
        } finally {
            Remove-Item -LiteralPath $protocolOutput -Force -ErrorAction SilentlyContinue
        }
        $payloadFiles = @(
            Get-ChildItem -LiteralPath $output -File -Recurse |
                Where-Object Name -ne 'build-manifest.json' |
                Sort-Object FullName |
                ForEach-Object {
                    [ordered]@{
                        path = $_.FullName.Substring($output.Length + 1).Replace('\', '/')
                        bytes = $_.Length
                        sha256 = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
                    }
                }
        )
        $buildManifest = [ordered]@{
            schema_version = 1
            product = 'SayFlex'
            version = $sourceVersion
            protocol_version = [int]$protocolVersion
            git_commit = $gitCommit
            cargo_lock_sha256 = (Get-FileHash -LiteralPath (Join-Path $rustRoot 'Cargo.lock') -Algorithm SHA256).Hash.ToLowerInvariant()
            built_utc = [DateTime]::UtcNow.ToString('o')
            toolchain = $toolchain
            files = $payloadFiles
        }
        if ($TestNvidia) {
            Assert-TestNvidiaSourceUnchanged -RepositoryPath $rustRoot -Snapshot $sourceSnapshot
            $buildManifest.channel = 'test-nvidia'
            $buildManifest.build_kind = 'local_test'
            $buildManifest.official_release = $false
            $buildManifest.source_snapshot = $sourceSnapshot
            Assert-TestNvidiaPayload -AppDirectory $output -Manifest ([pscustomobject]$buildManifest)
        }
        else {
            # The build takes most of an hour. A file edited meanwhile would be
            # in the payload while the manifest names a commit without it.
            $dirty = @(& git -C $rustRoot status --porcelain)
            if ($LASTEXITCODE -ne 0 -or $dirty.Count -ne 0) {
                throw 'The worktree changed during the build. The payload does not match the recorded commit.'
            }
            $builtCommit = (& git -C $rustRoot rev-parse HEAD).Trim()
            if ($LASTEXITCODE -ne 0 -or $builtCommit -ne $gitCommit) {
                throw 'HEAD moved during the build. The payload does not match the recorded commit.'
            }
        }
        $buildManifest | ConvertTo-Json -Depth 8 |
            Set-Content -LiteralPath (Join-Path $output 'build-manifest.json') -Encoding utf8

        & (Join-Path $PSScriptRoot 'validate-release.ps1') `
            -CudaToolkitRoot $cudaRoot `
            -AppDirectory $output `
            -BuildPathRoots @($sourcePaths | ForEach-Object { $_.Path }) `
            -TestNvidia:$TestNvidia
        if ($LASTEXITCODE -ne 0) { throw 'Release validation failed.' }
        $publishSucceeded = $true
    }
    finally {
        Pop-Location
    }
}
finally {
    Remove-Item -LiteralPath $cargoMessagesPath -Force -ErrorAction SilentlyContinue
    foreach ($name in $previousToolEnvironment.Keys) {
        [Environment]::SetEnvironmentVariable($name, $previousToolEnvironment[$name])
    }
    $env:CMAKE_CUDA_ARCHITECTURES = $previousCudaArchitectures
    $env:SAYFLEX_BUILD_COMMIT = $previousBuildCommit
    $env:FXTRANSLATE_REQUIRE_SIMD = $previousRequireSimd
    $env:CMAKE_C_FLAGS_RELEASE = $previousNativeCReleaseFlags
    $env:CMAKE_CXX_FLAGS_RELEASE = $previousNativeCxxReleaseFlags
    $env:CARGO_ENCODED_RUSTFLAGS = $previousEncodedRustFlags
    $env:CMAKE_CUDA_RUNTIME_LIBRARY = $previousCudaRuntimeLibrary
    foreach ($name in $previousGgml.Keys) {
        [Environment]::SetEnvironmentVariable($name, $previousGgml[$name])
    }
    $env:SAYFLEX_OCR_BUNDLE = $previousOcrBundle
    try {
        if ($stagingStarted -and -not $KeepBuildArtifacts -and -not $TestNvidia) {
            foreach ($target in $temporaryTargets) {
                if (Test-Path -LiteralPath $target) {
                    Assert-OwnedBuildTarget $target
                    Remove-Item -LiteralPath $target -Recurse -Force
                }
            }
        }
    } finally {
        $publishMutex.ReleaseMutex()
        $publishMutex.Dispose()
    }
}

if ($publishSucceeded) {
    $label = if ($TestNvidia) { 'SayFlex local NVIDIA test build' } else { 'SayFlex universal release' }
    Write-Host "$label staged at $output"
}
