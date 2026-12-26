Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;

public static class FixtureForeground
{
    [DllImport("user32.dll")] private static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr hwnd, IntPtr processId);
    [DllImport("kernel32.dll")] private static extern uint GetCurrentThreadId();
    [DllImport("user32.dll")] private static extern bool AttachThreadInput(uint source, uint target, bool attach);
    [DllImport("user32.dll")] private static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern uint GetClipboardSequenceNumber();

    public static void Focus(IntPtr hwnd)
    {
        uint current = GetCurrentThreadId();
        uint foreground = GetWindowThreadProcessId(GetForegroundWindow(), IntPtr.Zero);
        bool attached = foreground != 0 && foreground != current &&
                        AttachThreadInput(current, foreground, true);
        try { SetForegroundWindow(hwnd); }
        finally { if (attached) AttachThreadInput(current, foreground, false); }
    }
}
'@

$form = [System.Windows.Forms.Form]::new()
$form.Text = 'SayFlex Insertion Fixture'
$form.StartPosition = 'Manual'
$form.Location = [System.Drawing.Point]::new(80, 80)
$form.Size = [System.Drawing.Size]::new(640, 240)

# Opt in with an exact synthetic marker already in the clipboard.
$previousClipboardText = $env:SAYFLEX_INSERTION_SMOKE_E1_CLIPBOARD_TEXT
$delayedClipboardRead = $env:SAYFLEX_RUN_INSERTION_SMOKE -eq '1' -and
    -not [string]::IsNullOrWhiteSpace($previousClipboardText)
if ($delayedClipboardRead) {
    $transcript = $env:SAYFLEX_INSERTION_SMOKE_TEXT
    if ([string]::IsNullOrWhiteSpace($transcript) -or $transcript -ceq $previousClipboardText) {
        throw 'E1 requires distinct synthetic clipboard and transcript markers.'
    }
    if ([System.Windows.Forms.Clipboard]::GetText() -cne $previousClipboardText) {
        throw 'E1 requires the synthetic clipboard marker before starting InputHost.'
    }
    Add-Type -ReferencedAssemblies 'System.Windows.Forms.dll' -TypeDefinition @'
using System;
using System.Windows.Forms;

public sealed class SayFlexDelayedClipboardTextBox : TextBox
{
    public event EventHandler PasteRequested;

    protected override bool ProcessCmdKey(ref Message msg, Keys keyData)
    {
        if (keyData != (Keys.Control | Keys.V))
            return base.ProcessCmdKey(ref msg, keyData);

        EventHandler handler = PasteRequested;
        if (handler != null)
            handler(this, EventArgs.Empty);
        return true;
    }
}
'@
    $editor = [SayFlexDelayedClipboardTextBox]::new()
    $script:pasteRequests = 0
    $script:clipboardRead = $null
    $script:pasteTimer = [System.Windows.Forms.Timer]::new()
    $script:pasteTimer.Interval = 4000
    $editor.Add_PasteRequested({
        $script:pasteRequests++
        if ($script:pasteRequests -eq 1) {
            $script:pasteSequence = [FixtureForeground]::GetClipboardSequenceNumber()
            $script:pasteWait = [System.Diagnostics.Stopwatch]::StartNew()
            $script:pasteTimer.Start()
        }
    })
    $script:pasteTimer.Add_Tick({
        $script:pasteTimer.Stop()
        $script:clipboardRead = [ordered]@{
            delay_ms = $script:pasteWait.ElapsedMilliseconds
            sequence_at_paste = $script:pasteSequence
            sequence_at_read = [FixtureForeground]::GetClipboardSequenceNumber()
            host_exited_before_read = $script:insertionProcess.HasExited
            field_text = $null
            result = 'read_failed'
        }
        try {
            $editor.SelectedText = [System.Windows.Forms.Clipboard]::GetText()
            $script:clipboardRead.result = if ($editor.Text -ceq $transcript) {
                'transcript'
            } elseif ($editor.Text -ceq $previousClipboardText) {
                'previous_clipboard'
            } elseif ($editor.Text.Length -eq 0) {
                'empty'
            } else {
                'unexpected_text'
            }
            # Record actual field text only when it matches a synthetic marker.
            if ($script:clipboardRead.result -in @('transcript', 'previous_clipboard', 'empty')) {
                $script:clipboardRead.field_text = $editor.Text
            }
        } catch {
            $script:clipboardRead.error = $_.Exception.GetType().FullName
        }
    })
} else {
    $editor = [System.Windows.Forms.TextBox]::new()
}
$editor.Multiline = $true
$editor.Dock = [System.Windows.Forms.DockStyle]::Fill
$editor.Font = [System.Drawing.Font]::new('Segoe UI', 14)
$script:inputDelayApplied = $false
$editor.Add_KeyPress({
    param($sender, $eventArgs)
    if (
        -not $script:inputDelayApplied -and
        $env:SAYFLEX_INSERTION_SMOKE_INPUT_DELAY_MS
    ) {
        $script:inputDelayApplied = $true
        Start-Sleep -Milliseconds ([int]$env:SAYFLEX_INSERTION_SMOKE_INPUT_DELAY_MS)
    }
})
$form.Controls.Add($editor)

$form.Add_Shown({
    $editor.Focus()
    if (
        $env:SAYFLEX_RUN_INSERTION_SMOKE -ne '1'
    ) {
        return
    }

    $form.TopMost = $true
    $rustRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
    $hostPath = if ($env:SAYFLEX_INSERTION_SMOKE_HOST_PATH) {
        $env:SAYFLEX_INSERTION_SMOKE_HOST_PATH
    } else {
        Join-Path $rustRoot 'target\debug\sayflex-input-host.exe'
    }
    if ($delayedClipboardRead) {
        $env:SAYFLEX_INSERTION_SMOKE_FORCE_CLIPBOARD_TRANSACTION = '1'
        $env:SAYFLEX_INSERTION_SMOKE_DISABLE_UIA_VERIFY = '1'
        $script:e1ReceiptPath = Join-Path $rustRoot 'target\insertion-smoke-e1.json'
        $null = [System.IO.Directory]::CreateDirectory((Split-Path -Parent $script:e1ReceiptPath))
        [System.IO.File]::WriteAllText($script:e1ReceiptPath, '')
    }
    $outputName = if ($delayedClipboardRead) { 'insertion-smoke-e1' } else { 'insertion-smoke' }
    $outputPath = Join-Path $rustRoot "target\$outputName.out"
    $errorPath = Join-Path $rustRoot "target\$outputName.err"
    $resultPath = Join-Path $rustRoot "target\$outputName.txt"
    $script:insertionOutputPath = $outputPath
    $script:insertionResultPath = $resultPath
    $script:insertionErrorPath = $errorPath
    [System.IO.File]::WriteAllText($outputPath, '')
    [System.IO.File]::WriteAllText($errorPath, '')
    if (-not $delayedClipboardRead) {
        [System.IO.File]::WriteAllText($resultPath, '')
    }
    $handle = $form.Handle.ToInt64()
    $text = $env:SAYFLEX_INSERTION_SMOKE_TEXT
    $smokeArgument = '--insertion-smoke'
    $env:SAYFLEX_INSERTION_SMOKE_HWND = [string]$handle
    $env:SAYFLEX_INSERTION_SMOKE_TEXT = $text
    $env:SAYFLEX_INSERTION_SMOKE_DELAY_MS = '600'
    [FixtureForeground]::Focus($form.Handle)
    if ($delayedClipboardRead) {
        $form.Activate()
        [void]$editor.Focus()
    }
    $script:insertionProcess = Start-Process `
        -FilePath $hostPath `
        -ArgumentList $smokeArgument `
        -RedirectStandardOutput $outputPath `
        -RedirectStandardError $errorPath `
        -WindowStyle Hidden `
        -PassThru
    $script:insertionDeadline = [DateTime]::UtcNow.AddSeconds(20)

    $script:insertionTimer = [System.Windows.Forms.Timer]::new()
    $script:insertionTimer.Interval = 25
    $script:insertionTimer.Add_Tick({
        $timedOut = [DateTime]::UtcNow -ge $script:insertionDeadline
        if ($delayedClipboardRead -and ($timedOut -or
                ($null -ne $script:clipboardRead -and $script:insertionProcess.HasExited))) {
            $receipt = [ordered]@{
                requested_delay_ms = $script:pasteTimer.Interval
                paste_requests = $script:pasteRequests
                timed_out = $timedOut
                clipboard_read = $script:clipboardRead
                host_exit_code = $(if ($script:insertionProcess.HasExited) { $script:insertionProcess.ExitCode })
                host_reported_unconfirmed = $(if ($script:insertionProcess.HasExited) {
                    [System.IO.File]::ReadAllText($script:insertionErrorPath).Contains(
                        'paste was dispatched but delivery is unconfirmed'
                    )
                })
            }
            [System.IO.File]::WriteAllText($script:e1ReceiptPath, ($receipt | ConvertTo-Json -Depth 4))
            if ($timedOut -or $script:clipboardRead.result -ne 'transcript' -or
                $script:clipboardRead.delay_ms -le 2500 -or $script:pasteRequests -ne 1 -or
                # The host may say that it saw no read within its time.
                -not ($receipt.host_exit_code -eq 0 -or $receipt.host_reported_unconfirmed)) {
                $script:insertionFailure = "delayed clipboard read did not deliver the exact transcript. See $script:e1ReceiptPath"
            }
            $script:insertionTimer.Stop()
            $form.Close()
            return
        }
        if ($timedOut) {
            $script:insertionFailure = "timed out waiting for exact text; received: $($editor.Text)"
            $script:insertionTimer.Stop()
            $form.Close()
            return
        }
        if ($delayedClipboardRead) {
            # InputHost can exit ambiguously at 2.5s, before the fixture reads at 4s.
            return
        }
        if ($env:SAYFLEX_INSERTION_SMOKE_OBSERVE_CLIPBOARD -eq '1') {
            [void][System.Windows.Forms.Clipboard]::GetText()
        }
        [FixtureForeground]::Focus($form.Handle)
        $form.Activate()
        $editor.Focus()
        if (
            -not (Test-Path -LiteralPath $script:insertionOutputPath) -or
            (Get-Item -LiteralPath $script:insertionOutputPath).Length -eq 0
        ) {
            if ($script:insertionProcess.HasExited) {
                $script:insertionFailure = Get-Content -LiteralPath $script:insertionErrorPath -Raw -ErrorAction SilentlyContinue
                $script:insertionTimer.Stop()
                $form.Close()
            }
            return
        }
        if ($editor.Text -eq $env:SAYFLEX_INSERTION_SMOKE_TEXT) {
            $script:insertionTimer.Stop()
            [System.IO.File]::WriteAllText($script:insertionResultPath, $editor.Text)
            $form.Close()
        }
    })
    $script:insertionTimer.Start()
})

[System.Windows.Forms.Application]::Run($form)
if ($delayedClipboardRead) {
    $script:pasteTimer.Dispose()
}
if ($script:insertionFailure) {
    throw "insertion smoke failed: $script:insertionFailure"
}
