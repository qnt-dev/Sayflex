[CmdletBinding()]
param(
    [string]$Version,
    [switch]$SkipPublish,
    [ValidatePattern('^[0-9A-Fa-f]{40}$')]
    [string]$SigningThumbprint,
    [switch]$RequireSignature,
    [string]$VulkanTarget,
    [switch]$KeepBuildArtifacts,
    [switch]$TestNvidia
)

$ErrorActionPreference = 'Stop'
if ($TestNvidia -and ($RequireSignature -or -not [string]::IsNullOrWhiteSpace($SigningThumbprint))) {
    throw 'The local test installer cannot use public-release signing options.'
}
if ($RequireSignature -and [string]::IsNullOrWhiteSpace($SigningThumbprint)) {
    throw '-RequireSignature requires -SigningThumbprint.'
}
$rustRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$workspaceVersion = (
    Select-String -Path (Join-Path $rustRoot 'Cargo.toml') -Pattern '^version = "(.+)"' |
        Select-Object -First 1
).Matches[0].Groups[1].Value
if ([string]::IsNullOrWhiteSpace($Version)) {
    $Version = $workspaceVersion
} elseif ($Version -ne $workspaceVersion) {
    throw "Installer version $Version does not match workspace version $workspaceVersion."
}

$compilerCandidates = @(
    (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'),
    'C:\Program Files (x86)\Inno Setup 6\ISCC.exe'
)
$compiler = $compilerCandidates |
    Where-Object { Test-Path -LiteralPath $_ } |
    Select-Object -First 1
if (-not $compiler) {
    throw 'Inno Setup 6 was not found.'
}
$compilerVersion = (Get-Item -LiteralPath $compiler).VersionInfo.ProductVersion

if (-not $SkipPublish) {
    & (Join-Path $PSScriptRoot 'publish.ps1') `
        -Configuration Release `
        -SigningThumbprint $SigningThumbprint `
        -RequireSignature:$RequireSignature `
        -VulkanTarget $VulkanTarget `
        -InstallerCompilerVersion $compilerVersion `
        -KeepBuildArtifacts:$KeepBuildArtifacts `
        -TestNvidia:$TestNvidia
    if ($LASTEXITCODE -ne 0) {
        throw 'Rust publishing failed.'
    }
}

$appRelative = if ($TestNvidia) { 'dist\test-nvidia\app' } else { 'dist\app' }
$appDirectory = Join-Path $rustRoot $appRelative
if ($SkipPublish -or $TestNvidia) {
    # Check a reused payload before Inno writes or signs a new installer.
    & (Join-Path $PSScriptRoot 'validate-release.ps1') -AppDirectory $appDirectory -TestNvidia:$TestNvidia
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
$compilerArguments += (Join-Path $rustRoot 'installer\SayFlex.iss')
& $compiler @compilerArguments
if ($LASTEXITCODE -ne 0) {
    throw 'Inno Setup compilation failed.'
}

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
    -RequireSignature:$RequireSignature `
    -TestNvidia:$TestNvidia
if ($LASTEXITCODE -ne 0) {
    throw 'The installer did not pass validation.'
}

Write-Host "SayFlex installer created: $installer"
