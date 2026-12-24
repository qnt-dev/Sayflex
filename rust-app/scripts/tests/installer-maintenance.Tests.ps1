$ErrorActionPreference = 'Stop'

Import-Module (Join-Path $PSScriptRoot '..\release-toolchain.psm1') -Force

function Test-RetiredFileCleanup([string]$Compiler, [string]$Fixture, [string]$Policy, [string[]]$RetiredNames) {
    # Run only {app} delete rules from this channel's preprocessed installer.
    $section = [regex]::Match($Policy, '(?ms)^\[InstallDelete\]\r?\n(.*?)(?=^\[|\z)').Groups[1].Value
    $localRules = ($section -split '\r?\n' | Where-Object { $_ -match '^Type: .*; Name: "\{app\}\\' }) -join "`r`n"
    $localRules | Should Not Match '\.\.'
    $dirs = [regex]::Match($Policy, '(?ms)^\[Dirs\]\r?\n(.*?)(?=^\[|\z)').Groups[1].Value
    $files = [regex]::Match($Policy, '(?ms)^\[Files\]\r?\n(.*?)(?=^\[|\z)').Groups[1].Value
    $check = [regex]::Match($Policy, '(?ms)^function VerifiedInstallDirectory\b.*?^end;').Value
    $message = [regex]::Match($Policy, '(?m)^RetiredFileInUse=.*$').Value
    $startupGuard = [regex]::Match($Policy, '(?ms)^function CreateInstallMutex\b.*?^procedure DeinitializeSetup;\r?\n.*?^end;').Value
    if ($startupGuard) {
        $fixtureMutex = "Local\SayFlex.UpgradeFixture.$([Guid]::NewGuid().ToString('N'))"
        $fixtureMutexes = @($fixtureMutex, "$fixtureMutex.StyleFlex", "$fixtureMutex.RustVoice")
        $processorApi = [regex]::Match($Policy, '(?ms)^function IsProcessorFeaturePresent\b.*?^  PF_SSE4_2_INSTRUCTIONS_AVAILABLE = [0-9]+;').Value
        $processor = [regex]::Match($Policy, '(?ms)^function UnsupportedProcessorMessage\b.*?^end;').Value
        $canonical = [regex]::Match($Policy, '(?ms)^function CanonicalInstallPath\b.*?^end;').Value
        $prepare = [regex]::Match($Policy, '(?ms)^function PrepareToInstall\b.*?^end;').Value
        $startupGuard = $startupGuard.Replace('Local\SayFlex.Desktop', $fixtureMutexes[0])
        $startupGuard = $startupGuard.Replace('Local\StyleFlex.Desktop', $fixtureMutexes[1])
        $startupGuard = $startupGuard.Replace('Local\RustVoice.Desktop', $fixtureMutexes[2])
        $startupGuard = @"
$processorApi
$processor
$canonical
$startupGuard
$prepare
procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssInstall) and
      (not CheckForMutexes('$($fixtureMutexes[0])') or
       not CheckForMutexes('$($fixtureMutexes[1])') or
       not CheckForMutexes('$($fixtureMutexes[2])')) then
    RaiseException('Upgrade fixture lost the reserved application mutexes before installing');
end;
"@
        $message += "`r`n" + [regex]::Match($Policy, '(?m)^CloseRunningAppToInstall=.*$').Value
        $message += "`r`n" + [regex]::Match($Policy, '(?m)^ProcessorTooOld=.*$').Value
    }
    $app = Join-Path $Fixture 'previous-install'
    New-Item -ItemType Directory -Path "$app\Assets" | Out-Null
    foreach ($name in @('SayFlex.InputHost.exe', 'DesktopPet.exe', 'Assets\StoreLogo.png')) {
        [IO.File]::WriteAllText((Join-Path $app $name), $name)
    }
    [IO.File]::WriteAllText((Join-Path $app 'SayFlex.exe'), 'previous version')
    $staged = Join-Path $Fixture 'staged-test-payload'
    $legacy = Join-Path $staged 'Assets\legacy'
    $stagedPets = Join-Path $legacy 'pet-assets'
    New-Item -ItemType Directory -Path (Join-Path $stagedPets 'sprites') -Force | Out-Null
    [IO.File]::WriteAllText((Join-Path $staged 'SayFlex.exe'), 'updated version')
    [IO.File]::WriteAllText((Join-Path $legacy 'kept.txt'), 'control')
    [IO.File]::WriteAllText((Join-Path $stagedPets 'sprites\orb.png'), 'retired asset')
    foreach ($name in ($RetiredNames | Where-Object { $_ -ne 'pet-assets' })) {
        [IO.File]::WriteAllText((Join-Path $legacy $name), 'retired executable')
    }
    $files = $files -replace '(?m)^Source: "[^"]+"', ('Source: "{0}\*"' -f $staged)
    $harness = Join-Path $Fixture 'upgrade.iss'
    @"
[Setup]
AppId=SayFlex-Cleanup-Fixture-$([Guid]::NewGuid().ToString('N'))
AppName=Retired file cleanup fixture
AppVersion=1
DefaultDirName=$app
Uninstallable=no
PrivilegesRequired=lowest
UsePreviousAppDir=no
CloseApplications=no
RestartApplications=no
OutputDir=$Fixture
OutputBaseFilename=cleanup-test
[InstallDelete]
$localRules
[Dirs]
$dirs
[Files]
$files
[CustomMessages]
$message
[Code]
$check
$startupGuard
"@ | Set-Content -LiteralPath $harness -Encoding UTF8
    $output = & $Compiler /Q $harness 2>&1
    if ($LASTEXITCODE -ne 0) { throw "Cleanup fixture failed to compile: $output" }
    $setup = Join-Path $Fixture 'cleanup-test.exe'
    $args = '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART'
    if ($startupGuard) {
        $sentinel = Join-Path $app 'SayFlex.Pet.exe'
        [IO.File]::WriteAllText($sentinel, 'retired file before upgrade')
        foreach ($blockedMutex in $fixtureMutexes) {
            $running = [Threading.Mutex]::new($false, $blockedMutex)
            try {
                $log = Join-Path $Fixture "running-$([Array]::IndexOf($fixtureMutexes, $blockedMutex)).log"
                $run = Start-Process -FilePath $setup -ArgumentList "$args /LOG=`"$log`"" -WindowStyle Hidden -PassThru -Wait
                $run.ExitCode | Should Be 7 # PrepareToInstall rejected the upgrade.
                $installLog = Get-Content -LiteralPath $log -Raw
                $installLog | Should Match ([regex]::Escape($blockedMutex))
                $installLog | Should Not Match 'Starting the installation process\.'
                [IO.File]::ReadAllText($sentinel) | Should Be 'retired file before upgrade'
                [IO.File]::ReadAllText((Join-Path $app 'SayFlex.exe')) | Should Be 'previous version'
                (Join-Path $app 'Assets\legacy\kept.txt') | Should Not Exist
            } finally { $running.Dispose() }
        }
    }
    $lockFiles = foreach ($name in $RetiredNames) {
        if ($name -eq 'pet-assets') { 'pet-assets\sprites\orb.png' } else { $name }
    }
    foreach ($locked in $lockFiles) {
        $path = Join-Path $app $locked
        [IO.Directory]::CreateDirectory((Split-Path -Parent $path)) | Out-Null
        [IO.File]::WriteAllText($path, 'locked')
        $handle = [IO.File]::Open($path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
        try {
            $log = Join-Path $Fixture ("locked-{0}.log" -f ($locked -split '\\')[0])
            $run = Start-Process -FilePath $setup -ArgumentList "$args /LOG=`"$log`"" -WindowStyle Hidden -PassThru -Wait
            $run.ExitCode | Should Not Be 0
            (Get-Content -LiteralPath $log -Raw) | Should Match ([regex]::Escape(($locked -split '\\')[0]))
            [IO.File]::ReadAllText((Join-Path $app 'SayFlex.exe')) | Should Be 'previous version'
        } finally { $handle.Dispose() }
    }
    # An earlier failed attempt can already have removed the other unlocked paths.
    foreach ($name in $lockFiles) {
        $path = Join-Path $app $name
        [IO.Directory]::CreateDirectory((Split-Path -Parent $path)) | Out-Null
        [IO.File]::WriteAllText($path, 'unlocked')
    }
    if ($startupGuard) {
        # An update that SayFlex started waits for SayFlex to close.
        $closing = [Threading.Mutex]::new($false, $fixtureMutexes[0])
        try {
            $run = Start-Process -FilePath $setup -ArgumentList "$args /RELAUNCH=1" -WindowStyle Hidden -PassThru
            $null = $run.Handle # Keeps the exit code readable.
            $run.WaitForExit(3000) | Should Be $false
            [IO.File]::ReadAllText((Join-Path $app 'SayFlex.exe')) | Should Be 'previous version'
        } finally { $closing.Dispose() }
        $run.WaitForExit(30000) | Should Be $true
    } else {
        $run = Start-Process -FilePath $setup -ArgumentList $args -WindowStyle Hidden -PassThru -Wait
    }
    $run.ExitCode | Should Be 0
    [IO.File]::ReadAllText((Join-Path $app 'SayFlex.exe')) | Should Be 'updated version'
    foreach ($name in $RetiredNames) {
        (Join-Path $app $name) | Should Not Exist
        (Join-Path $app "Assets\legacy\$name") | Should Not Exist
    }
    [IO.File]::ReadAllText((Join-Path $app 'Assets\legacy\kept.txt')) | Should Be 'control'
    foreach ($name in @('SayFlex.InputHost.exe', 'DesktopPet.exe', 'Assets\StoreLogo.png')) {
        [IO.File]::ReadAllText((Join-Path $app $name)) | Should Be $name
    }
}

function Get-RetiredFixtureNames {
    'SayFlex.Companion.exe', 'SayFlex.Pet.exe', 'sayflex-companion-renderer.exe', 'pet-assets'
}

Describe 'Installer upgrade start and mutation order' {
    It 'blocks production setup before file changes and retains Restart Manager' {
        $source = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\..\installer\SayFlex.iss') -Raw
        $setup = [regex]::Match($source, '(?ms)^\[Setup\]\r?\n(.*?)(?=^\[)').Groups[1].Value
        $setup | Should Not Match '(?m)^AppMutex=.*Local\\SayFlex\.Desktop'
        $setup | Should Match '(?m)^CloseApplications=yes\r?$'

        $deletes = [regex]::Match($source, '(?ms)^\[InstallDelete\]\r?\n(.*?)(?=^\[)').Groups[1].Value
        $deletes | Should Not Match 'BeforeInstall:\s*ReserveInstallMutexes'
        $source | Should Match '(?ms)^function PrepareToInstall\b.*?^  Result := ReserveInstallMutexes;'
        $source | Should Match '(?m)^AppMutex=Local\\SayFlex\.TestNvidia\.Desktop\r?$'
    }

    It 'opens the new version only after an update that SayFlex started' {
        $source = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\..\installer\SayFlex.iss') -Raw
        $run = [regex]::Match($source, '(?ms)^\[Run\]\r?\n.*?^#else\r?\n(.*?)^#endif').Groups[1].Value
        $launches = @($run -split '\r?\n' | Where-Object { $_ -match '^Filename:.*AppExeName' })
        $launches.Count | Should Be 2
        $launches[0] | Should Match 'skipifsilent'
        $launches[1] | Should Match 'skipifnotsilent; Check: StartedBySayFlex$'
        # The application must find its own mutex free when Setup opens it.
        $source | Should Match '(?ms)CurStep = ssPostInstall.*?ReleaseInstallMutexes;'
    }
}

Describe 'Installer retired path coverage' {
    It 'covers every forbidden staging path in upgrade cleanup and the pre-copy guard' {
        $retiredNames = Get-RetiredFixtureNames
        $source = Get-Content -LiteralPath (Join-Path $PSScriptRoot '..\..\installer\SayFlex.iss') -Raw
        $stagedNames = [regex]::Matches($source, '(?:File|Dir)Exists\(StageDir \+ "([^"]+)"\)') |
            ForEach-Object { $_.Groups[1].Value }
        ($stagedNames | Sort-Object) -join '|' | Should Be (($retiredNames | Sort-Object) -join '|')

        $deletes = [regex]::Match($source, '(?ms)^\[InstallDelete\]\r?\n(.*?)(?=^\[|\z)').Groups[1].Value
        $guard = [regex]::Match($source, '(?ms)^function VerifiedInstallDirectory\b.*?^end;').Value
        foreach ($name in $retiredNames) {
            $type = if ($name -eq 'pet-assets') { 'filesandordirs' } else { 'files' }
            $deletes | Should Match ([regex]::Escape(('Type: {0}; Name: "{{app}}\{1}"' -f $type, $name)))
            $guard | Should Match ([regex]::Escape("'$name'"))
        }
    }
}

Describe 'Installer maintenance decisions and language requests' -Tag 'InstallerCompiler' {
    It 'runs the compiled maintenance helpers and upgrade cleanup in isolated install directories' {
        $retiredNames = Get-RetiredFixtureNames
        $compiler = Resolve-ReleaseInnoCompiler
        $installer = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..\installer\SayFlex.iss'))
        foreach ($testChannel in @($false, $true)) {
            $fixture = Join-Path $TestDrive ([Guid]::NewGuid().ToString('N'))
            New-Item -ItemType Directory -Path $fixture | Out-Null
            Set-Content -LiteralPath (Join-Path $fixture 'SayFlex.exe') -Value 'fixture'
            Set-Content -LiteralPath (Join-Path $fixture 'LICENSE.txt') -Value 'license fixture' -Encoding ascii
            Set-Content -LiteralPath (Join-Path $fixture 'sayflex-test-channel') -Value 'test-nvidia'
            $processed = Join-Path $fixture 'policy.iss'
            $wrapper = Join-Path $fixture 'preprocess.iss'
            $define = if ($testChannel) { '#define TestNvidia' } else { '' }
            @"
$define
#define AppSourceDir "$fixture"
[Setup]
SourceDir=$(Split-Path -Parent $installer)
#include "$installer"
#expr SaveToFile("$processed")
"@ | Set-Content -LiteralPath $wrapper -Encoding UTF8
            $output = & $compiler /Q "/O$fixture" /O- $wrapper 2>&1
            if ($LASTEXITCODE -ne 0) { throw "Installer preprocessing failed: $output" }
            $policy = Get-Content -LiteralPath $processed -Encoding UTF8 -Raw
            if ($testChannel) {
                $policy | Should Match '(?m)^AppMutex=Local\\SayFlex\.TestNvidia\.Desktop\r?$'
                $policy | Should Not Match '(?m)^function ReserveInstallMutexes\b'
            } else {
                $policy | Should Not Match '(?m)^AppMutex='
                $policy | Should Match '(?m)^  Result := ReserveInstallMutexes;'
            }
            Test-RetiredFileCleanup $compiler $fixture $policy $retiredNames
            foreach ($name in $retiredNames) {
                $stale = Join-Path $fixture $name
                $type = if ($name -eq 'pet-assets') { 'Directory' } else { 'File' }
                New-Item -ItemType $type -Path $stale | Out-Null
                # Windows PowerShell exposes the expected compiler stderr as ErrorRecords.
                $rejected = & {
                    $ErrorActionPreference = 'Continue'
                    & $compiler /Q "/O$fixture" /O- $wrapper 2>&1
                }
                $LASTEXITCODE | Should Not Be 0
                ($rejected -join "`n") | Should Match 'retired'
                Remove-Item -LiteralPath $stale -Force
            }
            $code = [regex]::Match($policy, '(?ms)^\[Code\]\r?\n(.*)\z').Groups[1].Value
            $messages = [regex]::Match($policy, '(?ms)^\[CustomMessages\]\r?\n(.*?)(?=^\[|\z)').Groups[1].Value
            $languages = [regex]::Match($policy, '(?ms)^\[Languages\]\r?\n(.*?)(?=^\[|\z)').Groups[1].Value
            $result = Join-Path $fixture 'result.txt'
            $harness = Join-Path $fixture 'harness.iss'
            @"
[Setup]
AppName=Installer policy test
AppVersion=1
DefaultDirName=$fixture\unused
CreateAppDir=no
Uninstallable=no
PrivilegesRequired=lowest
ShowLanguageDialog=no
CloseApplications=no
OutputDir=$fixture
OutputBaseFilename=policy-test
[Languages]
$languages
[CustomMessages]
$messages
[Code]
$code
procedure Report(Value: String);
begin
  if not SaveStringToFile('$result', UTF8Encode(Value + #13#10), True) then
    RaiseException('Cannot write test output');
end;
function InitializeSetup: Boolean;
var
  FirstId, SecondId, Summary: String;
begin
  Report(OwnUninstallKey);
  Report(InstallationAction(False, '', '0.8.11'));
  Report(InstallationAction(True, '0.8.10', '0.8.11'));
  Report(InstallationAction(True, '0.8.11', '0.8.11'));
  Report(InstallationAction(True, '0.8.11.0', '0.8.11'));
  Report(InstallationAction(True, '0.8.12', '0.8.11'));
  Report(InstallationAction(True, 'unknown', '0.8.11'));
  Report(IntToStr(Ord(ShouldApplyInstallerLanguage(True, True, False))));
  Report(IntToStr(Ord(ShouldApplyInstallerLanguage(True, True, True))));
  Report(IntToStr(Ord(ShouldApplyInstallerLanguage(True, False, False))));
  Report(IntToStr(Ord(ShouldApplyInstallerLanguage(False, True, False))));
  Report(IntToStr(Ord(KeepsShortcutChoice(True, True, False, False))));
  Report(IntToStr(Ord(KeepsShortcutChoice(True, True, False, True))));
  Report(IntToStr(Ord(KeepsShortcutChoice(True, True, True, False))));
  Report(IntToStr(Ord(KeepsShortcutChoice(True, False, False, False))));
  Report(IntToStr(Ord(KeepsShortcutChoice(False, True, False, False))));
  FirstId := NewInstallationId;
  SecondId := NewInstallationId;
  Report(FirstId);
  Report(SecondId);
  Report(InstallerLanguageRequest('russian', FirstId));
  Report(InstallerLanguageRequest('brazilianportuguese', SecondId));
  Report(InstallerLanguageRequest('english', FirstId));
  Report(InstallerLanguageRequest('ukrainian', FirstId));
  Report(InstallerLanguageRequest('spanish', FirstId));
  Report(InstallerLanguageRequest('german', FirstId));
  Report(InstallerLanguageRequest('french', FirstId));
  Report(InstallerLanguageRequest('italian', FirstId));
  Report(InstallerLanguageRequest('korean', FirstId));
  ExistingInstallation := True;
  ExistingVersion := '0.8.10';
  ExistingDirectory := 'C:\Fixture\Existing';
  ExplicitInstallerLanguage := True;
  Summary := MaintenanceSummary;
  StringChangeEx(Summary, #13#10, '|', True);
  Report(Summary);
  Report(InstallerLanguageDisplayName);
  { Returning False aborts before InitializeWizard, files, registry or Run. }
  Result := False;
end;
"@ | Set-Content -LiteralPath $harness -Encoding UTF8
            $output = & $compiler /Q $harness 2>&1
            if ($LASTEXITCODE -ne 0) { throw "Installer policy harness failed to compile: $output" }
            $language = if ($testChannel) { 'russian' } else { 'english' }
            $run = Start-Process -FilePath (Join-Path $fixture 'policy-test.exe') -ArgumentList "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /LANG=$language" -WindowStyle Hidden -PassThru -Wait
            $run.ExitCode | Should Be 1 # InitializeSetup intentionally returns False.
            $lines = @(Get-Content -LiteralPath $result -Encoding UTF8)
            $id = if ($testChannel) { '{62070119-61B5-41BE-A387-381D775B526B}' } else { '{BE541A7B-AF41-4F29-8D3F-D9F75AB68F66}' }
            $lines[0] | Should Be "Software\Microsoft\Windows\CurrentVersion\Uninstall\${id}_is1"
            ($lines[1..6] -join ',') | Should Be 'InstallAction,UpdateAction,ReinstallAction,ReinstallAction,ReplaceAction,ReplaceAction'
            ($lines[7..10] -join ',') | Should Be '0,1,1,1'
            # A silent update leaves a deleted shortcut deleted.
            ($lines[11..15] -join ',') | Should Be '0,1,1,1,1'
            $lines = @($lines[0..10] + $lines[16..($lines.Count - 1)])
            $lines[11] | Should Match '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
            $lines[12] | Should Match '^[0-9a-f-]{36}$'
            $lines[11] | Should Not Be $lines[12]
            $request = $lines[13] | ConvertFrom-Json
            $request.language | Should Be 'russian'
            $request.installation_id | Should Be $lines[11]
            ($lines[14] | ConvertFrom-Json).language | Should Be 'brazilianportuguese'
            [Text.Encoding]::UTF8.GetByteCount($lines[14]) | Should BeLessThan 257
            $requests = @($lines[13..21] | ForEach-Object { $_ | ConvertFrom-Json })
            ($requests.language -join ',') | Should Be 'russian,brazilianportuguese,english,ukrainian,spanish,german,french,italian,korean'
            $lines[22] | Should Match '0\.8\.10'
            $lines[22] | Should Match 'C:\\Fixture\\Existing'
            $lines[22] | Should Not Match '%n|%[123]'
            if ($testChannel) {
                $lines[22] | Should Match 'Настройки, история, скачанные модели'
                $lines[22] | Should Match 'Язык приложения после установки: Русский'
                $lines[23] | Should Be 'Русский'
            } else {
                $lines[22] | Should Match 'settings, history, downloaded models'
                $lines[22] | Should Match 'Application language after installation: English'
                $lines[23] | Should Be 'English'
            }
            (Test-Path -LiteralPath (Join-Path $fixture 'unused')) | Should Be $false
        }
    }
}
