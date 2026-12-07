$ErrorActionPreference = 'Stop'

Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;

public static class FixtureForeground
{
    [DllImport("user32.dll")] private static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern uint GetClipboardSequenceNumber();
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr hwnd, IntPtr processId);
    [DllImport("kernel32.dll")] private static extern uint GetCurrentThreadId();
    [DllImport("user32.dll")] private static extern bool AttachThreadInput(uint source, uint target, bool attach);
    [DllImport("user32.dll")] private static extern bool SetForegroundWindow(IntPtr hwnd);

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

Add-Type -ReferencedAssemblies System.Windows.Forms,System.Drawing -TypeDefinition @'
using System;
using System.Windows.Forms;

public sealed class ShortcutSelectionFixture : Form
{
    private const int WmCopy = 0x0301;
    private readonly ShortcutOnlyTextBox editor = new ShortcutOnlyTextBox();

    public int ControlCCount { get; private set; }

    public ShortcutSelectionFixture()
    {
        Text = "SayFlex Shortcut Selection Fixture";
        StartPosition = FormStartPosition.Manual;
        Location = new System.Drawing.Point(80, 360);
        Size = new System.Drawing.Size(640, 240);
        KeyPreview = true;

        editor.Multiline = true;
        editor.Dock = DockStyle.Fill;
        editor.Font = new System.Drawing.Font("Segoe UI", 14);
        editor.Text = "SAYFLEX_SHORTCUT_SELECTION_TEXT";
        Controls.Add(editor);

        Shown += (_, __) => SelectFixtureText();
        Activated += (_, __) => SelectFixtureText();
        KeyDown += OnKeyDown;
    }

    private void SelectFixtureText()
    {
        editor.Focus();
        editor.SelectAll();
    }

    private void OnKeyDown(object sender, KeyEventArgs args)
    {
        if (args.Control && !args.Alt && !args.Shift && args.KeyCode == Keys.C)
        {
            ControlCCount++;
            Clipboard.SetText(editor.SelectedText);
            args.Handled = true;
            args.SuppressKeyPress = true;
        }
    }

    private sealed class ShortcutOnlyTextBox : TextBox
    {
        protected override void WndProc(ref Message message)
        {
            if (message.Msg == WmCopy)
            {
                return;
            }
            base.WndProc(ref message);
        }
    }
}
'@

$form = [ShortcutSelectionFixture]::new()
if ($env:SAYFLEX_RUN_SELECTION_SMOKE -ne '1') {
    [System.Windows.Forms.Application]::Run($form)
    return
}

$fixtureProcess = [System.Diagnostics.Process]::GetCurrentProcess().ProcessName
if ($fixtureProcess -notin @('powershell', 'pwsh')) {
    throw "Run the unsupported-host fixture in its own PowerShell process, got $fixtureProcess"
}
$marker = $env:SAYFLEX_SELECTION_SMOKE_CLIPBOARD_MARKER
if ([string]::IsNullOrWhiteSpace($marker)) {
    throw 'Set SAYFLEX_SELECTION_SMOKE_CLIPBOARD_MARKER to a synthetic marker before running this fixture'
}
$rustRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$outputDirectory = Join-Path $rustRoot 'target'
$null = [System.IO.Directory]::CreateDirectory($outputDirectory)
$hostPath = if ($env:SAYFLEX_SELECTION_SMOKE_HOST_PATH) {
    $env:SAYFLEX_SELECTION_SMOKE_HOST_PATH
} else {
    Join-Path $outputDirectory 'debug\sayflex-input-host.exe'
}
$startInfo = [System.Diagnostics.ProcessStartInfo]::new()
$startInfo.FileName = (Resolve-Path -LiteralPath $hostPath).Path
$startInfo.Arguments = '--selection-capture-smoke'
$startInfo.UseShellExecute = $false
$startInfo.CreateNoWindow = $true
$startInfo.RedirectStandardOutput = $true
$startInfo.RedirectStandardError = $true
$startInfo.EnvironmentVariables['SAYFLEX_SELECTION_SMOKE_DELAY_MS'] = '300'

$inputHost = [System.Diagnostics.Process]::new()
$inputHost.StartInfo = $startInfo
$timer = [System.Windows.Forms.Timer]::new()
$timer.Interval = 25
$script:inputHostStarted = $false
$script:startupError = $null
$script:exitObservedMs = $null
$script:captureClock = [System.Diagnostics.Stopwatch]::new()

$timer.Add_Tick({
    $elapsed = $script:captureClock.ElapsedMilliseconds
    if ($inputHost.HasExited) {
        if ($null -eq $script:exitObservedMs) {
            $script:exitObservedMs = $elapsed
        }
        # Keep pumping messages briefly to detect a late Ctrl+C callback.
        if ($elapsed -ge $script:exitObservedMs + 100) {
            $timer.Stop()
            $form.Close()
        }
        return
    }
    if ($elapsed -ge 25000) {
        $timer.Stop()
        $form.Close()
        return
    }
    [FixtureForeground]::Focus($form.Handle)
    $form.Activate()
})

$form.Add_Shown({
    try {
        $form.TopMost = $true
        [FixtureForeground]::Focus($form.Handle)
        [System.Windows.Forms.Clipboard]::SetText($marker)
        $script:clipboardSequenceBefore = [FixtureForeground]::GetClipboardSequenceNumber()
        if ($script:clipboardSequenceBefore -eq 0 -or
            [System.Windows.Forms.Clipboard]::GetText() -cne $marker) {
            throw 'The synthetic clipboard marker could not be verified before capture'
        }
        $startInfo.EnvironmentVariables['SAYFLEX_SELECTION_SMOKE_HWND'] = $form.Handle.ToInt64().ToString()
        $script:inputHostStarted = $inputHost.Start()
        if (-not $script:inputHostStarted) {
            throw 'Could not start the InputHost selection smoke process'
        }
        $script:stdout = $inputHost.StandardOutput.ReadToEndAsync()
        $script:stderr = $inputHost.StandardError.ReadToEndAsync()
        $script:captureClock.Start()
        $timer.Start()
    } catch {
        $script:startupError = $_
        $form.Close()
    }
})

try {
    [System.Windows.Forms.Application]::Run($form)
    if ($script:startupError) {
        throw $script:startupError
    }
    if (-not $script:inputHostStarted -or -not $inputHost.HasExited) {
        throw 'InputHost did not finish the unsupported-host selection smoke'
    }

    $stdout = $script:stdout.GetAwaiter().GetResult()
    $stderr = $script:stderr.GetAwaiter().GetResult()
    $clipboardMatches = [System.Windows.Forms.Clipboard]::GetText() -ceq $marker
    $clipboardSequenceAfter = [FixtureForeground]::GetClipboardSequenceNumber()
    $reportedNoText = $stderr -match '(?m)^Error: Clipboard\(NoText\)\r?$'
    $receipt = [ordered]@{
        fixture_process = $fixtureProcess
        input_host_exit_code = $inputHost.ExitCode
        input_host_reported_no_text = $reportedNoText
        input_host_produced_stdout = -not [string]::IsNullOrWhiteSpace($stdout)
        control_c_count = $form.ControlCCount
        clipboard_marker_unchanged = $clipboardMatches
        clipboard_sequence_before = $script:clipboardSequenceBefore
        clipboard_sequence_after = $clipboardSequenceAfter
    }
    [System.IO.File]::WriteAllText((Join-Path $outputDirectory 'shortcut-smoke.out'), $stdout)
    [System.IO.File]::WriteAllText((Join-Path $outputDirectory 'shortcut-smoke.err'), $stderr)
    $receiptJson = $receipt | ConvertTo-Json -Compress
    [System.IO.File]::WriteAllText((Join-Path $outputDirectory 'shortcut-smoke-receipt.json'), $receiptJson)

    if ($receipt.input_host_exit_code -eq 0 -or -not $receipt.input_host_reported_no_text -or
        $receipt.input_host_produced_stdout -or $receipt.control_c_count -ne 0 -or
        -not $receipt.clipboard_marker_unchanged -or
        $receipt.clipboard_sequence_before -ne $receipt.clipboard_sequence_after) {
        throw "Unsupported-host selection smoke failed. See target/shortcut-smoke-receipt.json and target/shortcut-smoke.err"
    }
    Write-Output $receiptJson
} finally {
    $timer.Dispose()
    if ($script:inputHostStarted -and -not $inputHost.HasExited) {
        $inputHost.Kill()
        $null = $inputHost.WaitForExit(3000)
    }
    $inputHost.Dispose()
    $form.Dispose()
}
