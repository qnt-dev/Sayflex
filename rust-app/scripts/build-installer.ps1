[CmdletBinding()]
param(
    [string]$Version,
    [switch]$SkipPublish,
    [ValidatePattern('^[0-9A-Fa-f]{40}$')]
    [string]$SigningThumbprint,
    [switch]$RequireSignature,
    [string]$VulkanTarget,
    [switch]$KeepBuildArtifacts,
    [switch]$TestNvidia,
    [switch]$PublicRelease,
    # The installer of an earlier build is the way back to it.
    [switch]$ReplaceInstaller
)

$ErrorActionPreference = 'Stop'
if ($TestNvidia -and ($PublicRelease -or $RequireSignature -or -not [string]::IsNullOrWhiteSpace($SigningThumbprint))) {
    throw 'The local test installer cannot use public-release mode or signing options.'
}
if ($RequireSignature -and [string]::IsNullOrWhiteSpace($SigningThumbprint)) {
    throw '-RequireSignature requires -SigningThumbprint.'
}
if ($PublicRelease -and $SkipPublish) {
    throw 'Public release packaging requires fresh staging.'
}
$rustRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
Import-Module (Join-Path $PSScriptRoot 'release-toolchain.psm1') -Force
Import-Module (Join-Path $PSScriptRoot 'release-validation.psm1') -Force
$toolchainPins = ConvertFrom-ReleaseToolchainPins $env:SAYFLEX_TOOLCHAIN_VERSIONS
$workspaceVersion = (
    Select-String -Path (Join-Path $rustRoot 'Cargo.toml') -Pattern '^version = "(.+)"' |
        Select-Object -First 1
).Matches[0].Groups[1].Value
if ([string]::IsNullOrWhiteSpace($Version)) {
    $Version = $workspaceVersion
} elseif ($Version -ne $workspaceVersion) {
    throw "Installer version $Version does not match workspace version $workspaceVersion."
}

if ($PublicRelease) {
    Assert-SayFlexPublicReleaseSource -RepositoryPath $rustRoot -Version $workspaceVersion
}
$existingInstaller = Join-Path $rustRoot "dist\SayFlex-$Version-win-x64-setup.exe"
if (-not $TestNvidia -and -not $ReplaceInstaller -and (Test-Path -LiteralPath $existingInstaller)) {
    throw "An installer for version $Version already exists. Raise the version, or pass -ReplaceInstaller to overwrite it."
}
$publishMutex = Enter-SayFlexPublishLock
try {
    $compiler = Resolve-ReleaseInnoCompiler
    $installerScript = Join-Path $rustRoot 'installer\SayFlex.iss'
    $compilerToolchain = Get-ReleaseInnoToolchain $compiler $installerScript
    $installerPins = @{}
    foreach ($key in $toolchainPins.Keys) {
        if ($key -like 'inno_setup*') { $installerPins[$key] = $toolchainPins[$key] }
    }
    Assert-ReleaseToolchainPins $installerPins $compilerToolchain

    $cudaToolkitRoot = $env:CUDA_PATH
    if (-not $SkipPublish) {
        $cudaToolkitRoot = (Resolve-ReleaseCudaToolkit -RequireCompiler).Root
        & (Join-Path $PSScriptRoot 'publish.ps1') `
            -Configuration Release `
            -SigningThumbprint $SigningThumbprint `
            -RequireSignature:$RequireSignature `
            -VulkanTarget $VulkanTarget `
            -CudaToolkitRoot $cudaToolkitRoot `
            -InstallerCompilerVersion $compilerToolchain.inno_setup `
            -InstallerCompilerSha256 $compilerToolchain.inno_setup_sha256 `
            -InstallerCompilerEngineSha256 $compilerToolchain.inno_setup_engine_sha256 `
            -InstallerCompilerInputsSha256 $compilerToolchain.inno_setup_inputs_sha256 `
            -KeepBuildArtifacts:$KeepBuildArtifacts `
            -TestNvidia:$TestNvidia `
            -PublicRelease:$PublicRelease
        if ($LASTEXITCODE -ne 0) {
            throw 'Rust publishing failed.'
        }
    }

    $appRelative = if ($TestNvidia) { 'dist\test-nvidia\app' } else { 'dist\app' }
    $appDirectory = Join-Path $rustRoot $appRelative
    if ($SkipPublish) {
        $buildManifest = Get-Content -LiteralPath (Join-Path $appDirectory 'build-manifest.json') -Raw | ConvertFrom-Json
        $stagedToolchain = $compilerToolchain.Clone()
        $recordedInstallerTools = @{}
        foreach ($entry in $buildManifest.toolchain.PSObject.Properties) {
            if ($entry.Name -like 'inno_setup*') {
                if ($entry.Name -eq 'inno_setup' -and $entry.Value -match '^0(?:\.0)*$') { continue }
                $recordedInstallerTools[$entry.Name] = $entry.Value
            } else {
                $stagedToolchain[$entry.Name] = $entry.Value
            }
        }
        Assert-ReleaseToolchainPins $toolchainPins $stagedToolchain
        Assert-ReleaseToolchainPins $recordedInstallerTools $compilerToolchain
    }
    if ($SkipPublish -or $TestNvidia) {
        # Check a reused payload before Inno writes or signs a new installer.
        & (Join-Path $PSScriptRoot 'validate-release.ps1') -AppDirectory $appDirectory `
            -CudaToolkitRoot $cudaToolkitRoot -TestNvidia:$TestNvidia
    }

    $compilerArguments = @("/DAppVersion=$Version", "/DAppSourceDir=$appDirectory")
    if ($SigningThumbprint) {
        # Inno replaces $q with quotes and $f with the quoted generated executable,
        # including the uninstaller that it embeds in the setup program.
        $signScript = Join-Path $PSScriptRoot 'sign-artifacts.ps1'
        $signCommand = 'powershell.exe -NoProfile -ExecutionPolicy Bypass -File $q{0}$q -Path $f -CertificateThumbprint {1}' -f $signScript, $SigningThumbprint
        $compilerArguments += @('/DSayFlexSign', "/SSayFlexSigning=$signCommand")
    }
    if ($TestNvidia) { $compilerArguments += '/DTestNvidia' }
    $compilerArguments += $installerScript
    Assert-ReleaseToolchainPins $compilerToolchain (Get-ReleaseInnoToolchain $compiler $installerScript)
    & $compiler @compilerArguments
    if ($LASTEXITCODE -ne 0) {
        throw 'Inno Setup compilation failed.'
    }
    Assert-ReleaseToolchainPins $compilerToolchain (Get-ReleaseInnoToolchain $compiler $installerScript)

    $installerRelative = if ($TestNvidia) {
        "dist\test-nvidia\SayFlex-$Version-nvidia-test-win-x64-setup.exe"
    } else { "dist\SayFlex-$Version-win-x64-setup.exe" }
    $installer = Join-Path $rustRoot $installerRelative
    $checksum = (Get-FileHash -LiteralPath $installer -Algorithm SHA256).Hash
    Set-Content -LiteralPath "$installer.sha256" -Encoding ascii -NoNewline -Value (
        "$checksum  $([System.IO.Path]::GetFileName($installer))"
    )

    # Checked here, after it exists and after its sidecar is written. The publish
    # script's own run of the validator happens before Inno Setup has produced
    # anything, so it can say nothing about this file.
    & (Join-Path $PSScriptRoot 'validate-release.ps1') `
        -AppDirectory $appDirectory `
        -InstallerPath $installer `
        -CudaToolkitRoot $cudaToolkitRoot `
        -RequireSignature:$RequireSignature `
        -TestNvidia:$TestNvidia
    if ($LASTEXITCODE -ne 0) {
        throw 'The installer did not pass validation.'
    }

    Write-Host "SayFlex installer created: $installer"
} finally {
    $publishMutex.ReleaseMutex()
    $publishMutex.Dispose()
}
