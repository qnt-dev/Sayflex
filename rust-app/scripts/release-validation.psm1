Set-StrictMode -Version Latest

function Assert-SayFlexPublicReleaseSource {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)]
        [string]$RepositoryPath,
        [Parameter(Mandatory)]
        [ValidatePattern('^[0-9A-Za-z][0-9A-Za-z.+-]*$')]
        [string]$Version
    )

    $tag = "v$Version"
    $tagRef = "refs/tags/$tag"
    $peeledTagRef = "$tagRef^{}"
    $commit = (& git -C $RepositoryPath rev-parse --verify HEAD) -join ''
    if ($LASTEXITCODE -ne 0 -or $commit -cnotmatch '^[0-9a-f]{40}$') {
        throw 'The public release source commit could not be identified.'
    }

    $localCommit = (& git -C $RepositoryPath rev-parse --verify --quiet "$tagRef^{commit}") -join ''
    if ($LASTEXITCODE -ne 0 -or $localCommit -cne $commit) {
        throw "The local public release tag $tag must point to HEAD."
    }

    $advertisedRefs = @(& git -C $RepositoryPath ls-remote --exit-code --tags origin $tagRef $peeledTagRef 2>$null)
    if ($LASTEXITCODE -ne 0) {
        throw "Origin did not confirm the public release tag $tag."
    }

    $remoteCommit = $null
    foreach ($line in $advertisedRefs) {
        $objectId, $ref = $line -split "`t", 2
        if ($ref -ceq $peeledTagRef) {
            $remoteCommit = $objectId
            break
        }
        if ($ref -ceq $tagRef) {
            $remoteCommit = $objectId
        }
    }
    if ($remoteCommit -cne $commit) {
        throw "The origin public release tag $tag does not point to the source commit $commit."
    }
}

function Get-SayFlexInteractiveSmokeCheckIds {
    @(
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
        'resource_game_budget'
        'gpu_counters_localized'
        'fresh_install'
        'upgrade_install'
    )
}

function Get-SayFlexAutomatedSmokeCheckIds {
    @('clipboard_delayed_image_fixture')
}

function Get-InstallerArtifactFailures {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)]
        [string]$InstallerPath,
        [Parameter(Mandatory)]
        [string]$ExpectedVersion,
        [switch]$RequireSignature
    )

    $failures = New-Object System.Collections.Generic.List[string]
    $resolved = [System.IO.Path]::GetFullPath($InstallerPath)
    if (-not (Test-Path -LiteralPath $resolved -PathType Leaf)) {
        $failures.Add("the installer named on the command line is not there: $resolved")
        return $failures
    }

    $installer = Get-Item -LiteralPath $resolved
    if ($installer.Name -notlike "*-$ExpectedVersion-*") {
        $failures.Add("$($installer.Name) is not the $ExpectedVersion installer")
    }

    $sidecar = "$resolved.sha256"
    if (-not (Test-Path -LiteralPath $sidecar -PathType Leaf)) {
        $failures.Add("$($installer.Name) has no .sha256 beside it")
    } else {
        $parts = "$(Get-Content -LiteralPath $sidecar -Raw)".Trim() -split '\s+', 2
        $recorded = $parts[0].ToLowerInvariant()
        $recordedName = if ($parts.Count -gt 1) { $parts[1].Trim() } else { '' }
        $actual = (Get-FileHash -LiteralPath $resolved -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($recorded -ne $actual) {
            $failures.Add("$($installer.Name) does not match its .sha256")
        }
        if ($recordedName -ne $installer.Name) {
            $failures.Add("$($installer.Name) sidecar names '$recordedName' instead of the exact installer")
        }
    }

    if ($RequireSignature) {
        $signature = Get-AuthenticodeSignature -LiteralPath $resolved
        if ($signature.Status -ne [System.Management.Automation.SignatureStatus]::Valid) {
            $failures.Add(
                "$($installer.Name) does not carry a valid Authenticode signature (status: $($signature.Status))"
            )
        }
    }

    return $failures
}

function Test-SayFlexWitnessedTimestamp {
    param([AllowNull()][object]$Value)

    $witnessed = [DateTimeOffset]::MinValue
    return $Value -is [DateTime] -or $Value -is [DateTimeOffset] -or
        ($Value -is [string] -and [DateTimeOffset]::TryParse(
            $Value,
            [Globalization.CultureInfo]::InvariantCulture,
            [Globalization.DateTimeStyles]::RoundtripKind,
            [ref]$witnessed
        ))
}

function Get-SmokeEvidenceFailures {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)]
        [psobject]$Evidence,
        [Parameter(Mandatory)]
        [string]$ExpectedVersion,
        [Parameter(Mandatory)]
        [string]$ExpectedCommit,
        [Parameter(Mandatory)]
        [string]$ExpectedInstallerSha256,
        [Parameter(Mandatory)]
        [string[]]$AllowedChecks
    )

    $failures = New-Object System.Collections.Generic.List[string]
    $requiredFields = @(
        'schema_version', 'product', 'version', 'git_commit',
        'installer_sha256', 'witnessed_utc', 'checks'
    )
    foreach ($field in $requiredFields) {
        if ($null -eq $Evidence.PSObject.Properties[$field]) {
            $failures.Add("smoke evidence is missing '$field'")
        }
    }
    $knownFields = @($requiredFields)
    foreach ($field in $Evidence.PSObject.Properties.Name) {
        if ($knownFields -notcontains $field) {
            $failures.Add("smoke evidence contains unknown field '$field'")
        }
    }
    if ($failures.Count -gt 0) {
        return $failures
    }

    if ($Evidence.schema_version -ne 1) {
        $failures.Add("smoke evidence schema '$($Evidence.schema_version)' is unsupported")
    }
    if ($Evidence.product -ne 'SayFlex') {
        $failures.Add("smoke evidence names product '$($Evidence.product)', not SayFlex")
    }
    if ($Evidence.version -ne $ExpectedVersion) {
        $failures.Add("smoke evidence version '$($Evidence.version)' is not '$ExpectedVersion'")
    }
    if ($Evidence.git_commit -ne $ExpectedCommit) {
        $failures.Add("smoke evidence commit '$($Evidence.git_commit)' is not '$ExpectedCommit'")
    }
    if (-not "$($Evidence.installer_sha256)".Equals(
        $ExpectedInstallerSha256,
        [StringComparison]::OrdinalIgnoreCase)) {
        $failures.Add('smoke evidence installer SHA-256 does not match the exact installer')
    }
    if (-not (Test-SayFlexWitnessedTimestamp $Evidence.witnessed_utc)) {
        $failures.Add("smoke evidence witnessed_utc '$($Evidence.witnessed_utc)' is invalid")
    }

    if ($null -eq $Evidence.checks) {
        $failures.Add('smoke evidence checks must be an object')
        return $failures
    }
    foreach ($property in $Evidence.checks.PSObject.Properties) {
        if ($AllowedChecks -notcontains $property.Name) {
            $failures.Add("smoke evidence contains unknown or protected check '$($property.Name)'")
            continue
        }
        $status = "$($property.Value.status)".ToUpperInvariant()
        if ($status -notin @('PASS', 'FAIL', 'BLOCKED', 'NOT_RUN')) {
            $failures.Add("smoke evidence check '$($property.Name)' has invalid status '$status'")
        }
        if ([string]::IsNullOrWhiteSpace("$($property.Value.detail)")) {
            $failures.Add("smoke evidence check '$($property.Name)' has no detail")
        }
        if ($property.Name -eq 'screen_translation_monitor_dpi') {
            $scales = $property.Value.PSObject.Properties['scale_percentages']
            if ($null -eq $scales -and $status -ne 'PASS') { continue }
            if ($null -eq $scales -or $scales.Value -isnot [array]) {
                $failures.Add('screen_translation_monitor_dpi needs a scale_percentages array.')
                continue
            }
            $seen = New-Object 'System.Collections.Generic.HashSet[double]'
            foreach ($scale in $scales.Value) {
                $numeric = $scale -is [int] -or $scale -is [long] -or
                    $scale -is [double] -or $scale -is [decimal]
                if (-not $numeric -or $scale -le 0 -or [double]::IsNaN($scale) -or
                    [double]::IsInfinity($scale) -or -not $seen.Add($scale)) {
                    $failures.Add('scale_percentages must list each measured positive percentage once, as a number.')
                    break
                }
            }
            if ($status -eq 'PASS' -and $seen.Count -lt 2) {
                $failures.Add('A screen_translation_monitor_dpi PASS needs two distinct scale_percentages.')
            }
        }
    }
    return $failures
}

function Get-DelayedClipboardImageReceiptFailures {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)]
        [psobject]$Receipt,
        [Parameter(Mandatory)]
        [int[]]$ExpectedDelays,
        [Parameter(Mandatory)]
        [string[]]$ExpectedConsumers
    )

    $failures = New-Object System.Collections.Generic.List[string]
    foreach ($field in @(
        'schema_version',
        'product',
        'input_host_sha256',
        'witnessed_utc',
        'cases',
        'competitive_copy'
    )) {
        if ($null -eq $Receipt.PSObject.Properties[$field]) {
            $failures.Add("delayed-image receipt is missing '$field'")
        }
    }
    if ($failures.Count -gt 0) { return $failures }

    if ($Receipt.schema_version -ne 2) {
        $failures.Add("delayed-image receipt schema '$($Receipt.schema_version)' is unsupported")
    }
    if ($Receipt.product -ne 'SayFlex') {
        $failures.Add("delayed-image receipt names product '$($Receipt.product)', not SayFlex")
    }
    if ("$($Receipt.input_host_sha256)" -notmatch '^[0-9A-Fa-f]{64}$') {
        $failures.Add('delayed-image receipt has an invalid input-host SHA-256')
    }
    if (-not (Test-SayFlexWitnessedTimestamp $Receipt.witnessed_utc)) {
        $failures.Add("delayed-image receipt witnessed_utc '$($Receipt.witnessed_utc)' is invalid")
    }

    $cases = @($Receipt.cases)
    foreach ($consumer in $ExpectedConsumers) {
        if ([string]::IsNullOrWhiteSpace($consumer)) {
            $failures.Add('expected delayed-image consumer cannot be empty')
            continue
        }
        foreach ($delay in $ExpectedDelays) {
            $matching = @($cases | Where-Object {
                "$($_.consumer_process)" -ceq $consumer -and $_.delay_seconds -eq $delay
            })
            if ($matching.Count -ne 1) {
                $failures.Add(
                    "delayed-image receipt requires exactly one case for consumer '$consumer' at delay $delay seconds; found $($matching.Count)"
                )
            }
        }
    }

    foreach ($case in $cases) {
        $identity = "consumer '$($case.consumer_process)' at delay $($case.delay_seconds) seconds"
        if ([string]::IsNullOrWhiteSpace("$($case.provider_process)")) {
            $failures.Add("delayed-image case $identity has no provider process")
        }
        if ([string]::IsNullOrWhiteSpace("$($case.consumer_process)")) {
            $failures.Add("delayed-image case at delay $($case.delay_seconds) seconds has no consumer process")
        }
        $sourceHash = "$($case.source_sha256)"
        $receivedHash = "$($case.received_sha256)"
        if ($sourceHash -notmatch '^[0-9A-Fa-f]{64}$' -or
            $receivedHash -notmatch '^[0-9A-Fa-f]{64}$' -or
            -not $sourceHash.Equals($receivedHash, [StringComparison]::OrdinalIgnoreCase)) {
            $failures.Add("delayed-image case $identity has a changed image hash")
        }
        if ($case.responsive -ne $true) {
            $failures.Add("delayed-image case $identity did not remain responsive")
        }
        foreach ($exitCode in @(
            @('provider probe exit code', $case.provider_probe_exit_code),
            @('input-host exit code', $case.input_host_exit_code),
            @('consumer probe exit code', $case.consumer_probe_exit_code)
        )) {
            if ($exitCode[1] -ne 0) {
                $failures.Add("delayed-image case $identity has $($exitCode[0]) '$($exitCode[1])'")
            }
        }
        if ("$($case.status)" -cne 'PASS') {
            $failures.Add("delayed-image case $identity has status '$($case.status)', not PASS")
        }
    }

    $competitive = $Receipt.competitive_copy
    if ($null -eq $competitive) {
        $failures.Add('delayed-image receipt is missing competitive Copy evidence')
    } else {
        if ($competitive.materialized_by_non_target -ne $true) {
            $failures.Add('competitive Copy did not materialize the SayFlex payload from a non-target process')
        }
        if ([string]::IsNullOrWhiteSpace("$($competitive.expected_text)") -or
            "$($competitive.received_text)" -cne "$($competitive.expected_text)") {
            $failures.Add('competitive Copy text was overwritten during restoration')
        }
        $sourceHash = "$($competitive.source_sha256)"
        $receivedHash = "$($competitive.received_sha256)"
        if ($sourceHash -notmatch '^[0-9A-Fa-f]{64}$' -or
            $receivedHash -notmatch '^[0-9A-Fa-f]{64}$' -or
            -not $sourceHash.Equals($receivedHash, [StringComparison]::OrdinalIgnoreCase)) {
            $failures.Add('competitive Copy image was overwritten during restoration')
        }
        if ($competitive.input_host_exit_code -eq 0) {
            $failures.Add('competitive Copy was not reported as a superseded insertion')
        }
        if ($competitive.consumer_probe_exit_code -ne 0) {
            $failures.Add("competitive Copy consumer exit code is '$($competitive.consumer_probe_exit_code)'")
        }
        if ("$($competitive.status)" -cne 'PASS') {
            $failures.Add("competitive Copy status is '$($competitive.status)', not PASS")
        }
    }
    return $failures
}

function Get-RetiredCompanionPayloadFailures([string[]]$Paths) {
    foreach ($path in $Paths) {
        $relative = $path.Replace('\', '/')
        if ($relative -match '(^|/)(SayFlex\.(Companion|Pet)\.exe|sayflex-companion-renderer\.exe|pet-assets)(/|$)') {
            "retired application component in payload: $relative"
        }
    }
}

function Get-MsixLayoutFailures {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)]
        [string]$LayoutPath,
        [Parameter(Mandatory)]
        [string]$BuildManifestPath,
        [Parameter(Mandatory)]
        [string]$ExpectedIdentityName,
        [Parameter(Mandatory)]
        [string]$ExpectedPublisher
    )

    $failures = New-Object System.Collections.Generic.List[string]
    $layoutRoot = [System.IO.Path]::GetFullPath($LayoutPath)
    $buildManifestFile = [System.IO.Path]::GetFullPath($BuildManifestPath)
    if (-not (Test-Path -LiteralPath $layoutRoot -PathType Container)) {
        $failures.Add("MSIX layout is not there: $layoutRoot")
        return $failures
    }
    if (-not (Test-Path -LiteralPath $buildManifestFile -PathType Leaf)) {
        $failures.Add("staged build manifest is not there: $buildManifestFile")
        return $failures
    }

    try {
        $build = Get-Content -LiteralPath $buildManifestFile -Raw | ConvertFrom-Json
    } catch {
        $failures.Add("staged build manifest is unreadable: $($_.Exception.Message)")
        return $failures
    }
    if ($build.schema_version -ne 1 -or $build.product -ne 'SayFlex') {
        $failures.Add('staged build manifest has an unsupported identity or schema')
        return $failures
    }

    $appxManifestPath = Join-Path $layoutRoot 'AppxManifest.xml'
    if (-not (Test-Path -LiteralPath $appxManifestPath -PathType Leaf)) {
        $failures.Add('MSIX layout has no AppxManifest.xml')
        return $failures
    }
    try {
        [xml]$appx = Get-Content -LiteralPath $appxManifestPath -Raw
        $identity = $appx.Package.Identity
    } catch {
        $failures.Add("AppxManifest.xml is unreadable: $($_.Exception.Message)")
        return $failures
    }

    if ($identity.Name -cne $ExpectedIdentityName) {
        $failures.Add("MSIX identity '$($identity.Name)' is not '$ExpectedIdentityName'")
    }
    if ($identity.Publisher -cne $ExpectedPublisher) {
        $failures.Add("MSIX publisher '$($identity.Publisher)' is not '$ExpectedPublisher'")
    }
    $expectedPackageVersion = "$($build.version).0"
    if ($identity.Version -ne $expectedPackageVersion) {
        $failures.Add("MSIX version '$($identity.Version)' is not '$expectedPackageVersion'")
    }
    if ($identity.ProcessorArchitecture -ne 'x64') {
        $failures.Add("MSIX architecture '$($identity.ProcessorArchitecture)' is not 'x64'")
    }

    $requiredPackageFiles = @(
        @($build.files | ForEach-Object { "$($_.path)".Replace('\', '/') })
        'build-manifest.json'
        'AppxManifest.xml'
        'Assets/StoreLogo.png'
        'Assets/Square44x44Logo.png'
        'Assets/Square150x150Logo.png'
    ) | Sort-Object -Unique
    $layoutItems = @(Get-ChildItem -LiteralPath $layoutRoot -Recurse -Force)
    $paths = $layoutItems | ForEach-Object { $_.FullName.Substring($layoutRoot.Length + 1).Replace('\', '/') }
    Get-RetiredCompanionPayloadFailures $paths | ForEach-Object { $failures.Add($_) }
    $actualPackageFiles = @(
        $layoutItems | Where-Object { -not $_.PSIsContainer } |
            ForEach-Object { $_.FullName.Substring($layoutRoot.Length + 1).Replace('\', '/') } |
            Sort-Object -Unique
    )
    foreach ($difference in Compare-Object $requiredPackageFiles $actualPackageFiles) {
        if ($difference.SideIndicator -eq '=>') {
            $failures.Add("MSIX layout contains unexpected file '$($difference.InputObject)'")
        } else {
            $failures.Add("MSIX layout is missing '$($difference.InputObject)'")
        }
    }
    $layoutManifest = Join-Path $layoutRoot 'build-manifest.json'
    if ((Test-Path -LiteralPath $layoutManifest -PathType Leaf) -and
        (Get-FileHash -LiteralPath $layoutManifest -Algorithm SHA256).Hash -ne
            (Get-FileHash -LiteralPath $buildManifestFile -Algorithm SHA256).Hash) {
        $failures.Add('MSIX layout build-manifest.json differs from the staged build manifest')
    }

    foreach ($entry in @($build.files)) {
        $relative = "$($entry.path)".Replace('/', '\')
        $packaged = Join-Path $layoutRoot $relative
        if (-not (Test-Path -LiteralPath $packaged -PathType Leaf)) { continue }
        $item = Get-Item -LiteralPath $packaged
        $hash = (Get-FileHash -LiteralPath $packaged -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($item.Length -ne $entry.bytes -or $hash -ne "$($entry.sha256)".ToLowerInvariant()) {
            $failures.Add("$($entry.path) does not match the staged build manifest")
        }
    }

    return $failures
}

function Get-MsixArtifactFailures {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)]
        [string]$MsixPath,
        [Parameter(Mandatory)]
        [string]$BuildManifestPath,
        [Parameter(Mandatory)]
        [string]$ExpectedVersion,
        [Parameter(Mandatory)]
        [string]$ExpectedIdentityName,
        [Parameter(Mandatory)]
        [string]$ExpectedPublisher
    )

    $failures = New-Object System.Collections.Generic.List[string]
    $packagePath = [System.IO.Path]::GetFullPath($MsixPath)
    if (-not (Test-Path -LiteralPath $packagePath -PathType Leaf)) {
        $failures.Add("MSIX package is not there: $packagePath")
        return $failures
    }
    if (-not (Test-Path -LiteralPath $BuildManifestPath -PathType Leaf)) {
        $failures.Add("staged build manifest is not there: $BuildManifestPath")
        return $failures
    }
    $stagedManifestHash = (Get-FileHash -LiteralPath $BuildManifestPath -Algorithm SHA256).Hash
    $package = Get-Item -LiteralPath $packagePath
    if ($package.Name -notlike "*-$ExpectedVersion-*") {
        $failures.Add("$($package.Name) is not a $ExpectedVersion package")
    }
    $sidecar = "$packagePath.sha256"
    if (-not (Test-Path -LiteralPath $sidecar -PathType Leaf)) {
        $failures.Add("$($package.Name) has no .sha256 beside it")
    } else {
        $parts = "$(Get-Content -LiteralPath $sidecar -Raw)".Trim() -split '\s+', 2
        $actual = (Get-FileHash -LiteralPath $packagePath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($parts[0].ToLowerInvariant() -ne $actual) {
            $failures.Add("$($package.Name) does not match its .sha256")
        }
        if ($parts.Count -lt 2 -or $parts[1].Trim() -ne $package.Name) {
            $failures.Add("$($package.Name) sidecar does not name the exact package")
        }
    }

    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $archive = $null
    try {
        $archive = [System.IO.Compression.ZipFile]::OpenRead($packagePath)
        $entries = @{}
        Get-RetiredCompanionPayloadFailures ($archive.Entries | ForEach-Object FullName) |
            ForEach-Object { $failures.Add($_) }
        foreach ($entry in $archive.Entries) {
            if (-not [string]::IsNullOrEmpty($entry.Name)) {
                $entries[$entry.FullName.Replace('\', '/')] = $entry
            }
        }
        foreach ($required in @('AppxManifest.xml', 'build-manifest.json')) {
            if (-not $entries.ContainsKey($required)) {
                $failures.Add("MSIX package is missing '$required'")
            }
        }
        if ($failures.Count -gt 0) { return $failures }

        function Read-PackageText([System.IO.Compression.ZipArchiveEntry]$Entry) {
            $stream = $Entry.Open()
            try {
                $reader = New-Object System.IO.StreamReader($stream, [Text.Encoding]::UTF8, $true, 4096, $true)
                try { return $reader.ReadToEnd() } finally { $reader.Dispose() }
            } finally {
                $stream.Dispose()
            }
        }

        function Get-PackageEntryHash([System.IO.Compression.ZipArchiveEntry]$Entry) {
            $stream = $Entry.Open()
            try {
                return (Get-FileHash -InputStream $stream -Algorithm SHA256).Hash
            } finally {
                $stream.Dispose()
            }
        }

        if ((Get-PackageEntryHash $entries['build-manifest.json']) -ne $stagedManifestHash) {
            $failures.Add('MSIX package build-manifest.json differs from the staged build manifest')
            return $failures
        }

        [xml]$appx = Read-PackageText $entries['AppxManifest.xml']
        $identity = $appx.Package.Identity
        if ($identity.Name -cne $ExpectedIdentityName) {
            $failures.Add("MSIX identity '$($identity.Name)' is not '$ExpectedIdentityName'")
        }
        if ($identity.Publisher -cne $ExpectedPublisher) {
            $failures.Add("MSIX publisher '$($identity.Publisher)' is not '$ExpectedPublisher'")
        }
        if ($identity.Version -ne "$ExpectedVersion.0") {
            $failures.Add("MSIX version '$($identity.Version)' is not '$ExpectedVersion.0'")
        }

        $build = (Read-PackageText $entries['build-manifest.json']) | ConvertFrom-Json
        if ($build.schema_version -ne 1 -or $build.product -ne 'SayFlex' -or
            $build.version -ne $ExpectedVersion) {
            $failures.Add('the packaged build manifest has an unsupported or stale identity')
        }
        $expectedFiles = @(
            @($build.files | ForEach-Object { "$($_.path)".Replace('\', '/') })
            'build-manifest.json'
            'AppxManifest.xml'
            'Assets/StoreLogo.png'
            'Assets/Square44x44Logo.png'
            'Assets/Square150x150Logo.png'
        ) | Sort-Object -Unique
        $packageMetadata = @('[Content_Types].xml', 'AppxBlockMap.xml', 'AppxSignature.p7x', 'CodeIntegrity.cat')
        $actualFiles = @($entries.Keys | Where-Object { $packageMetadata -notcontains $_ } | Sort-Object)
        foreach ($difference in Compare-Object $expectedFiles $actualFiles) {
            if ($difference.SideIndicator -eq '=>') {
                $failures.Add("MSIX package contains unexpected file '$($difference.InputObject)'")
            } else {
                $failures.Add("MSIX package is missing '$($difference.InputObject)'")
            }
        }
        foreach ($declared in @($build.files)) {
            $name = "$($declared.path)".Replace('\', '/')
            if (-not $entries.ContainsKey($name)) { continue }
            $entry = $entries[$name]
            $hash = Get-PackageEntryHash $entry
            if ($entry.Length -ne $declared.bytes -or
                $hash -ne "$($declared.sha256)") {
                $failures.Add("$name does not match the packaged build manifest")
            }
        }
    } catch {
        $failures.Add("MSIX package is unreadable: $($_.Exception.Message)")
    } finally {
        if ($null -ne $archive) { $archive.Dispose() }
    }
    return $failures
}

function Enter-SayFlexPublishLock {
    param([string]$MutexName = 'Global\SayFlex.Publish')

    $mutex = [Threading.Mutex]::new($false, $MutexName)
    try {
        try {
            $acquired = $mutex.WaitOne(0)
        } catch {
            if ($_.Exception.GetBaseException() -isnot [Threading.AbandonedMutexException]) { throw }
            # Windows gives ownership to this thread when it reports abandonment.
            $acquired = $true
        }
        if (-not $acquired) {
            throw 'Another SayFlex publish or package operation owns the release staging directory.'
        }
        return $mutex
    } catch {
        $mutex.Dispose()
        throw
    }
}

function ConvertTo-SayFlexRegisteredFolder {
    param([Parameter(Mandatory)][object]$Value)

    if ($Value -isnot [string] -or [string]::IsNullOrWhiteSpace($Value) -or
        $Value -cne $Value.Trim() -or $Value -match '[\x00-\x1f<>"|?*]') {
        throw 'SayFlex uninstall registration has an invalid installed directory.'
    }
    $folder = $Value.Replace('/', '\')
    if ($folder -notmatch '^(?:[A-Za-z]:\\|\\\\[^\\]+\\[^\\]+(?:\\|$))' -or
        $folder.StartsWith('\\.\', [StringComparison]::Ordinal) -or
        $folder.Substring(2).Contains(':')) {
        throw 'SayFlex uninstall registration has an invalid installed directory.'
    }
    $fullPath = [IO.Path]::GetFullPath($folder)
    if ($fullPath.TrimEnd('\') -eq [IO.Path]::GetPathRoot($fullPath).TrimEnd('\')) {
        throw 'SayFlex uninstall registration must name an installed directory within a volume.'
    }
    return $fullPath.TrimEnd('\')
}

function Resolve-SayFlexRegisteredInstallDirectory {
    param(
        [AllowNull()][object]$AppPath,
        [AllowNull()][object]$InstallLocation,
        [switch]$TestNvidia
    )

    $appDirectory = if ($null -ne $AppPath) { ConvertTo-SayFlexRegisteredFolder $AppPath }
    $locationDirectory = if ($null -ne $InstallLocation) { ConvertTo-SayFlexRegisteredFolder $InstallLocation }
    if ($appDirectory -and $locationDirectory -and
        -not $appDirectory.Equals($locationDirectory, [StringComparison]::OrdinalIgnoreCase)) {
        throw 'SayFlex uninstall registration paths disagree.'
    }
    $installedDirectory = if ($appDirectory) { $appDirectory } else { $locationDirectory }
    if (-not $installedDirectory) {
        throw 'SayFlex uninstall registration does not specify the installed directory.'
    }
    $testDirectory = [IO.Path]::GetFullPath((Join-Path $env:LOCALAPPDATA 'Programs\SayFlex-Test-Nvidia')).TrimEnd('\')
    $isTestDirectory = $installedDirectory.Equals($testDirectory, [StringComparison]::OrdinalIgnoreCase)
    if ([bool]$TestNvidia -ne $isTestDirectory) {
        throw 'SayFlex uninstall registration points to an installed directory outside its channel.'
    }
    return $installedDirectory
}

function Get-SayFlexInstalledApplication {
    [CmdletBinding()]
    param([switch]$TestNvidia)

    # Inno installs per user in 64-bit mode for both channels.
    $appId = if ($TestNvidia) { '{62070119-61B5-41BE-A387-381D775B526B}' } else { '{BE541A7B-AF41-4F29-8D3F-D9F75AB68F66}' }
    $keyPath = "Software\Microsoft\Windows\CurrentVersion\Uninstall\$($appId)_is1"
    $hive = [Microsoft.Win32.RegistryKey]::OpenBaseKey(
        [Microsoft.Win32.RegistryHive]::CurrentUser,
        [Microsoft.Win32.RegistryView]::Registry64
    )
    try {
        $key = $hive.OpenSubKey($keyPath)
        if ($null -eq $key) {
            throw 'The installed copy has no SayFlex uninstall registration for the selected channel.'
        }
        try {
            $regOptions = [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames
            $appPath = $key.GetValue('Inno Setup: App Path', $null, $regOptions)
            $installLocation = $key.GetValue('InstallLocation', $null, $regOptions)
            $version = $key.GetValue('DisplayVersion', $null, $regOptions)
        } finally {
            $key.Dispose()
        }
    } finally {
        $hive.Dispose()
    }
    if ($version -isnot [string] -or [string]::IsNullOrWhiteSpace($version)) {
        throw 'SayFlex uninstall registration does not specify the installed version.'
    }
    $registration = @{ AppPath = $appPath; InstallLocation = $installLocation; TestNvidia = $TestNvidia }
    $directory = Resolve-SayFlexRegisteredInstallDirectory @registration
    if (-not $TestNvidia -and (Test-Path -LiteralPath (Join-Path $directory 'sayflex-test-channel'))) {
        throw 'SayFlex uninstall registration points to a test-NVIDIA installed directory.'
    }
    [pscustomobject]@{ Directory = $directory; Version = $version }
}

function Get-InstalledPayloadFilePaths {
    [CmdletBinding()]
    param([Parameter(Mandatory)][string]$AppDirectory)

    $root = [IO.Path]::GetFullPath($AppDirectory).TrimEnd('\', '/')
    $installerLocale = Join-Path $root 'installer-language'
    Get-ChildItem -LiteralPath $root -File -Recurse |
        Where-Object {
            $_.Name -notmatch '^unins\d+\.(exe|dat|msg)$' -and
            -not $_.FullName.Equals($installerLocale, [StringComparison]::OrdinalIgnoreCase)
        } |
        ForEach-Object { $_.FullName.Substring($root.Length + 1).Replace('\', '/') } |
        Sort-Object
}

function Get-SayFlexBuildPathFailures {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][string]$AppDirectory,
        [string[]]$BuildRoots = @()
    )

    try {
        $root = (Get-Item -LiteralPath $AppDirectory -ErrorAction Stop).FullName
        $paths = Get-InstalledPayloadFilePaths -AppDirectory $root -ErrorAction Stop
        if (-not ('SayFlex.Release.BuildPathScanner' -as [type])) {
            Add-Type -ErrorAction Stop -TypeDefinition @'
using System;
using System.IO;
using System.Text;

namespace SayFlex.Release
{
    public sealed class BuildPathScanner
    {
        private const int BlockSize = 128 * 1024;
        // A Windows long path can contain up to 32767 UTF-16 code units.
        private const int Lookahead = 32768 * 4;
        private static readonly Encoding Utf8 = new UTF8Encoding(false, true);
        private static readonly Encoding Utf16LE = new UnicodeEncoding(false, false, true);
        private static readonly Encoding Utf16BE = new UnicodeEncoding(true, false, true);
        private static readonly string[] NativeExtensions =
            { ".c", ".cc", ".cpp", ".cxx", ".h", ".hpp", ".cu", ".cuh" };
        private readonly string[] roots;

        public BuildPathScanner(string[] buildRoots)
        {
            roots = Array.ConvertAll(buildRoots, root =>
                Normalize((root ?? String.Empty).Trim()).TrimEnd('/'));
        }

        public int Scan(string filePath)
        {
            using (var stream = new FileStream(filePath, FileMode.Open, FileAccess.Read, FileShare.Read))
            {
                // Keep two bytes of lookbehind for a UNC root, and preserve the
                // complete candidate window for paths spanning a read boundary.
                var bytes = new byte[2 + BlockSize + Lookahead];
                int start = 0;
                int count = 0;
                int hits = 0;
                while (true)
                {
                    bool endOfFile = false;
                    while (count < bytes.Length)
                    {
                        int read = stream.Read(bytes, count, bytes.Length - count);
                        if (read == 0) { endOfFile = true; break; }
                        count += read;
                    }
                    int end = endOfFile ? count : start + BlockSize;
                    for (int i = start; i < end; i++)
                    {
                        hits |= ScanAt(bytes, count, i, 1, false, Utf8);
                        hits |= ScanAt(bytes, count, i, 2, false, Utf16LE);
                        hits |= ScanAt(bytes, count, i, 2, true, Utf16BE);
                        if (hits == 7) { return hits; }
                    }
                    if (endOfFile) { return hits; }
                    count -= end - 2;
                    Buffer.BlockCopy(bytes, end - 2, bytes, 0, count);
                    start = 2;
                }
            }
        }

        private int ScanAt(byte[] bytes, int count, int start, int unit, bool bigEndian, Encoding encoding)
        {
            if (count - start < 3 * unit) { return 0; }
            int first = ReadUnit(bytes, start, unit, bigEndian);
            if (!IsAsciiLetter(first) && !IsSlash(first)) { return 0; }
            int second = ReadUnit(bytes, start + unit, unit, bigEndian);
            int third = ReadUnit(bytes, start + 2 * unit, unit, bigEndian);
            bool drive = IsAsciiLetter(first) && second == ':' && IsSlash(third);
            // The final letter of a URL scheme also precedes a colon and slash.
            if (drive && start >= unit && third == '/' && count - start >= 4 * unit
                && ReadUnit(bytes, start + 3 * unit, unit, bigEndian) == '/'
                && IsAsciiLetter(ReadUnit(bytes, start - unit, unit, bigEndian)))
            {
                return 0;
            }
            bool unc = IsSlash(first) && IsSlash(second) && !IsSlash(third)
                && (start < unit || IsUncBoundary(ReadUnit(bytes, start - unit, unit, bigEndian)));
            if (!drive && !unc) { return 0; }

            int end = start + (drive ? 3 : 2) * unit;
            int limit = Math.Min(count, start + Lookahead);
            while (end <= limit - unit)
            {
                int character = ReadUnit(bytes, end, unit, bigEndian);
                if (character < 32 || character == '"' || character == '<' || character == '>'
                    || character == '|' || character == '?' || character == '*' || character == ':')
                {
                    break;
                }
                end += unit;
            }

            try
            {
                return Classify(Normalize(encoding.GetString(bytes, start, end - start).TrimEnd()), drive);
            }
            catch (DecoderFallbackException)
            {
                return 0;
            }
        }

        private int Classify(string path, bool drive)
        {
            int hits = 0;
            foreach (string root in roots)
            {
                if (root.Length > 0 && path.StartsWith(root, StringComparison.OrdinalIgnoreCase)
                    && (path.Length == root.Length || path[root.Length] == '/'))
                {
                    hits |= 1;
                    break;
                }
            }
            bool native = Array.Exists(NativeExtensions,
                suffix => path.EndsWith(suffix, StringComparison.OrdinalIgnoreCase));
            if (drive && path.IndexOf("/users/", 2, StringComparison.OrdinalIgnoreCase) == 2
                && path.IndexOf('/', 9) > 9
                && (native || path.EndsWith(".rs", StringComparison.OrdinalIgnoreCase)))
            {
                hits |= 2;
            }
            if (native && (HasComponent(path, "/whisper.cpp/src/")
                || HasComponent(path, "/whisper.cpp/include/")
                || HasComponent(path, "/whisper.cpp/ggml/")
                || (HasComponent(path, "/whisper-rs-sys-") && HasComponent(path, "/ggml/src/"))))
            {
                hits |= 4;
            }
            return hits;
        }

        private static bool HasComponent(string path, string component)
        {
            return path.IndexOf(component, StringComparison.OrdinalIgnoreCase) >= 0;
        }

        private static string Normalize(string path)
        {
            var result = new StringBuilder(path.Length);
            foreach (char character in path)
            {
                if (IsSlash(character))
                {
                    if (result.Length == 0 || result[result.Length - 1] != '/') { result.Append('/'); }
                }
                else { result.Append(character); }
            }
            return result.ToString();
        }

        private static int ReadUnit(byte[] bytes, int index, int unit, bool bigEndian)
        {
            if (unit == 1) { return bytes[index]; }
            return bigEndian ? (bytes[index] << 8) | bytes[index + 1]
                             : bytes[index] | (bytes[index + 1] << 8);
        }

        private static bool IsAsciiLetter(int character)
        {
            return (character >= 'A' && character <= 'Z') || (character >= 'a' && character <= 'z');
        }

        private static bool IsSlash(int character) { return character == '/' || character == '\\'; }
        private static bool IsUncBoundary(int character) { return character != ':' && !IsSlash(character); }
    }
}
'@
        }
        $scanner = [SayFlex.Release.BuildPathScanner]::new($BuildRoots)
    } catch {
        'binary-scan-unavailable: .'
        return
    }

    $categories = @('build-root', 'user-profile-source', 'whisper-native-source')
    foreach ($path in $paths) {
        if ([IO.Path]::GetExtension($path) -notin @('.exe', '.dll')) { continue }
        try {
            $hits = $scanner.Scan((Join-Path $root $path))
        } catch {
            "binary-scan-unavailable: $path"
            continue
        }
        for ($index = 0; $index -lt $categories.Count; $index++) {
            if ($hits -band (1 -shl $index)) { "$($categories[$index]): $path" }
        }
    }
}

function Get-DesktopInferenceImportFailures {
    [CmdletBinding()]
    param([Parameter(Mandatory)][string]$DesktopPath)

    # Inspect the actual PE import directory, not arbitrary matching strings.
    # The current desktop uses OpenGL; inference runtimes belong to workers.
    # Revisit this explicit boundary if the UI deliberately adopts D3D12.
    try {
        $bytes = [IO.File]::ReadAllBytes($DesktopPath)
        if ($bytes.Length -lt 64 -or [BitConverter]::ToUInt16($bytes, 0) -ne 0x5a4d) {
            throw 'missing DOS header'
        }
        $pe = [BitConverter]::ToInt32($bytes, 0x3c)
        if ($pe -lt 64 -or $pe + 24 -gt $bytes.Length -or
            [BitConverter]::ToUInt32($bytes, $pe) -ne 0x4550) { throw 'invalid PE header' }
        $sectionCount = [BitConverter]::ToUInt16($bytes, $pe + 6)
        $optionalSize = [BitConverter]::ToUInt16($bytes, $pe + 20)
        $optional = $pe + 24
        if ($optionalSize -lt 128 -or $optional + $optionalSize -gt $bytes.Length -or
            [BitConverter]::ToUInt16($bytes, $optional) -ne 0x20b) { throw 'expected a PE32+ image' }
        $importRva = [BitConverter]::ToUInt32($bytes, $optional + 120)
        $importSize = [BitConverter]::ToUInt32($bytes, $optional + 124)
        if ($importRva -eq 0) { return }
        $sections = @(
            for ($index = 0; $index -lt $sectionCount; $index++) {
                $section = $optional + $optionalSize + $index * 40
                [pscustomobject]@{
                    rva = [BitConverter]::ToUInt32($bytes, $section + 12)
                    size = [BitConverter]::ToUInt32($bytes, $section + 16)
                    raw = [BitConverter]::ToUInt32($bytes, $section + 20)
                }
            }
        )
        function Get-ImportFileOffset([uint32]$Rva) {
            foreach ($section in $sections) {
                if ([long]$Rva -ge $section.rva -and [long]$Rva -lt ([long]$section.rva + $section.size)) {
                    $offset = [long]$section.raw + $Rva - $section.rva
                    if ($offset -ge $bytes.Length) { throw 'import offset exceeds file size' }
                    return [int]$offset
                }
            }
            throw 'import RVA is outside the file sections'
        }
        $failures = New-Object System.Collections.Generic.List[string]
        $terminated = $false
        for ($index = 0; $index -lt [Math]::Floor($importSize / 20); $index++) {
            $descriptor = Get-ImportFileOffset ($importRva + $index * 20)
            $fields = @(0, 4, 8, 12, 16 | ForEach-Object { [BitConverter]::ToUInt32($bytes, $descriptor + $_) })
            if (@($fields | Where-Object { $_ -ne 0 }).Count -eq 0) { $terminated = $true; break }
            $nameOffset = Get-ImportFileOffset $fields[3]
            $nameLength = 0
            while ($nameLength -lt 260 -and $nameOffset + $nameLength -lt $bytes.Length -and
                $bytes[$nameOffset + $nameLength] -ne 0) { $nameLength++ }
            if ($nameLength -eq 260 -or $nameOffset + $nameLength -ge $bytes.Length) {
                throw 'unterminated import name'
            }
            $name = [Text.Encoding]::ASCII.GetString($bytes, $nameOffset, $nameLength)
            if ($name -match '^(DirectML|D3D12|onnxruntime[^\\/]*)\.dll$') {
                $failures.Add("SayFlex.exe directly imports $name; rebuild desktop separately from the OCR worker feature graph")
            }
        }
        if (-not $terminated) { throw 'unterminated import descriptor table' }
        return $failures
    } catch {
        return "SayFlex.exe PE import inspection failed: $($_.Exception.Message)"
    }
}

function Assert-SayFlexDebugSymbols {
    param(
        [Parameter(Mandatory)][string]$ExecutablePath,
        [Parameter(Mandatory)][string]$PdbPath
    )

    # DbgHelp reads the CodeView identity from the image and the stored identity
    # from the PDB independently, without loading the program or fetching symbols.
    if (-not ('SayFlex.Release.SymbolIndex' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;

namespace SayFlex.Release
{
    public static class SymbolIndex
    {
        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
        private struct IndexInfo
        {
            public uint SizeOfStruct;
            [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 261)] public string File;
            public int Stripped;
            public uint Timestamp;
            public uint Size;
            [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 261)] public string DbgFile;
            [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 261)] public string PdbFile;
            public Guid Guid;
            public uint Signature;
            public uint Age;
        }

        [DefaultDllImportSearchPaths(DllImportSearchPath.System32)]
        [DllImport("dbghelp.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
        [return: MarshalAs(UnmanagedType.Bool)]
        private static extern bool SymSrvGetFileIndexInfoW(string path, ref IndexInfo info, uint flags);

        public static string ReadIdentity(string path)
        {
            var info = new IndexInfo { SizeOfStruct = (uint)Marshal.SizeOf(typeof(IndexInfo)) };
            if (!SymSrvGetFileIndexInfoW(path, ref info, 0))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            if (info.Guid == Guid.Empty || info.Age == 0)
                throw new InvalidOperationException("debug symbol GUID or age is missing");
            return info.Guid.ToString("N") + ":" + info.Age;
        }

        public static string ReadPdbIdentity(string path)
        {
            // The generic DbgHelp call also accepts executable bytes in the PDB slot.
            using (var pdb = new BinaryReader(File.OpenRead(path)))
            {
                const string signature = "Microsoft C/C++ MSF 7.00\r\n\u001aDS\0\0\0";
                if (Encoding.ASCII.GetString(pdb.ReadBytes(signature.Length)) != signature)
                    throw new InvalidDataException("expected a Microsoft PDB file");
                return ReadIdentity(path);
            }
        }
    }
}
'@
    }

    $executableName = [IO.Path]::GetFileName($ExecutablePath)
    try {
        $executableIdentity = [SayFlex.Release.SymbolIndex]::ReadIdentity($ExecutablePath)
        $pdbIdentity = [SayFlex.Release.SymbolIndex]::ReadPdbIdentity($PdbPath)
    } catch {
        throw "Could not read the debug symbol identity for ${executableName}. $($_.Exception.GetBaseException().Message)"
    }
    if ($executableIdentity -cne $pdbIdentity) {
        throw "The staged debug symbols do not match $executableName."
    }
}

function Assert-SayFlexControlFlowGuard {
    param([Parameter(Mandatory)][string]$Path)

    $reader = [IO.BinaryReader]::new([IO.File]::OpenRead($Path))
    try {
        if ($reader.ReadUInt16() -ne 0x5a4d) { throw 'invalid DOS header' }
        $reader.BaseStream.Position = 0x3c
        $pe = $reader.ReadUInt32()
        $reader.BaseStream.Position = $pe
        if ($reader.ReadUInt32() -ne 0x4550) { throw 'invalid PE signature' }
        $reader.BaseStream.Position = $pe + 6
        $sectionCount = $reader.ReadUInt16()
        $reader.BaseStream.Position = $pe + 20
        $optionalSize = $reader.ReadUInt16()
        $optional = $pe + 24
        $reader.BaseStream.Position = $optional
        if ($optionalSize -lt 200 -or $reader.ReadUInt16() -ne 0x20b) {
            throw 'expected a PE32+ optional header with a load-config directory'
        }
        $reader.BaseStream.Position = $optional + 70
        if (($reader.ReadUInt16() -band 0x4000) -eq 0) { throw 'Guard CF PE flag is absent' }
        $reader.BaseStream.Position = $optional + 108
        if ($reader.ReadUInt32() -lt 11) { throw 'load-config data directory is absent' }

        # PE32+ directory entry 10 locates IMAGE_LOAD_CONFIG_DIRECTORY64.
        $reader.BaseStream.Position = $optional + 192
        $loadRva = $reader.ReadUInt32()
        $loadLength = $reader.ReadUInt32()
        if ($loadRva -eq 0 -or $loadLength -lt 148) { throw 'load-config directory is missing or truncated' }

        for ($index = 0; $index -lt $sectionCount; $index++) {
            $reader.BaseStream.Position = $optional + $optionalSize + $index * 40 + 12
            $sectionRva = $reader.ReadUInt32()
            $rawLength = $reader.ReadUInt32()
            $rawOffset = $reader.ReadUInt32()
            if ($loadRva -lt $sectionRva) { continue }
            $sectionOffset = [long]$loadRva - $sectionRva
            if ($sectionOffset + 148 -gt $rawLength) { continue }
            $loadOffset = $rawOffset + $sectionOffset
            $reader.BaseStream.Position = $loadOffset
            if ($reader.ReadUInt32() -lt 148) { throw 'load-config structure is truncated' }
            $reader.BaseStream.Position = $loadOffset + 128
            $table = $reader.ReadUInt64()
            $count = $reader.ReadUInt64()
            $flags = $reader.ReadUInt32()
            if (($flags -band 0x500) -ne 0x500 -or $table -eq 0 -or $count -eq 0) {
                throw 'Guard CF instrumentation or function table is absent'
            }
            return
        }
        throw 'load-config directory is outside the PE file sections'
    } catch {
        throw "$([IO.Path]::GetFileName($Path)) is missing active Control Flow Guard: $($_.Exception.Message)"
    } finally {
        $reader.Dispose()
    }
}

Export-ModuleMember -Function Assert-SayFlexPublicReleaseSource, Assert-SayFlexControlFlowGuard, Assert-SayFlexDebugSymbols, Enter-SayFlexPublishLock, Get-SayFlexInteractiveSmokeCheckIds, Get-SayFlexAutomatedSmokeCheckIds, Get-InstallerArtifactFailures, Get-SmokeEvidenceFailures, Get-DelayedClipboardImageReceiptFailures, Get-MsixLayoutFailures, Get-MsixArtifactFailures, Get-DesktopInferenceImportFailures, Get-SayFlexInstalledApplication, Get-InstalledPayloadFilePaths, Get-RetiredCompanionPayloadFailures, Get-SayFlexBuildPathFailures
