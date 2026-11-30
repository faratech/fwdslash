# Read-only resolver process benchmark. No installation or navigation occurs.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string[]] $Executable,
    [ValidateRange(5, 1000)][int] $Samples = 30
)
$ErrorActionPreference = 'Stop'
if (-not ('FswAudit.Memory' -as [type])) {
    Add-Type @'
using System;
using System.Runtime.InteropServices;
namespace FswAudit {
    [StructLayout(LayoutKind.Sequential)]
    public struct Counters {
        public uint Size, PageFaults;
        public UIntPtr PeakWorkingSet, WorkingSet, PeakPagedPool, PagedPool;
        public UIntPtr PeakNonPagedPool, NonPagedPool, Pagefile, PeakPagefile;
    }
    public static class Memory {
        [DllImport("psapi.dll", SetLastError=true)]
        public static extern bool GetProcessMemoryInfo(IntPtr process, ref Counters counters, uint size);
    }
}
'@
}
$paths = @($Executable | ForEach-Object { (Resolve-Path -LiteralPath $_).Path })
$rows = for ($sample = 0; $sample -lt $Samples; $sample++) {
    # Alternate binaries within each round to reduce time/order bias.
    $order = if ($sample % 2) { @($paths[($paths.Count - 1)..0]) } else { $paths }
    foreach ($binary in $order) {
        $info = [Diagnostics.ProcessStartInfo]::new($binary)
        $info.UseShellExecute = $false
        $info.CreateNoWindow = $true
        $info.RedirectStandardOutput = $true
        $info.RedirectStandardError = $true
        $info.ArgumentList.Add('resolve')
        $info.ArgumentList.Add('/Ubuntu/tmp')
        $process = [Diagnostics.Process]::new()
        $process.StartInfo = $info
        try {
            $timer = [Diagnostics.Stopwatch]::StartNew()
            if (-not $process.Start()) { throw 'Process did not start' }
            $handle = $process.Handle
            $stdout = $process.StandardOutput.ReadToEndAsync()
            $stderr = $process.StandardError.ReadToEndAsync()
            if (-not $process.WaitForExit(10000)) {
                $process.Kill()
                throw 'Resolver exceeded 10 seconds'
            }
            $timer.Stop()
            $null = $stdout.GetAwaiter().GetResult()
            $null = $stderr.GetAwaiter().GetResult()
            if ($process.ExitCode -ne 0) { throw "Resolver exited $($process.ExitCode)" }
            $counters = [FswAudit.Counters]::new()
            $counters.Size = [Runtime.InteropServices.Marshal]::SizeOf($counters)
            $available = [FswAudit.Memory]::GetProcessMemoryInfo($handle, [ref]$counters, $counters.Size)
            [pscustomobject]@{
                Executable = $binary
                Sample = $sample
                ElapsedMs = $timer.Elapsed.TotalMilliseconds
                CpuMs = $process.TotalProcessorTime.TotalMilliseconds
                # Aggregate faults only; this API does not distinguish hard/soft.
                PageFaults = if ($available) { $counters.PageFaults } else { $null }
                PeakWorkingSetBytes = if ($available) { $counters.PeakWorkingSet.ToUInt64() } else { $null }
            }
        } finally { $process.Dispose() }
    }
}
$rows | ConvertTo-Json
