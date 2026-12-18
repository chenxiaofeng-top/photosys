#Requires -Version 7.0
param(
    [Parameter(Mandatory)] [string] $Runner,
    [Parameter(Mandatory)] [string] $OutputDirectory,
    [string] $Test = 'library::index_benchmark::benchmark_index_pipeline',
    [string] $BaselineDirectory,
    [ValidateRange(0, 127)] [int] $GpuIndex = 0
)

$ErrorActionPreference = 'Stop'
$runnerPath = (Resolve-Path -LiteralPath $Runner).Path
$outputPath = (Resolve-Path -LiteralPath $OutputDirectory).Path
$utf8 = [System.Text.UTF8Encoding]::new($false)
$start = [System.Diagnostics.ProcessStartInfo]::new($runnerPath)
foreach ($argument in @('--exact', $Test, '--ignored', '--nocapture', '--test-threads=1')) {
    $start.ArgumentList.Add($argument)
}
$start.UseShellExecute = $false
$start.CreateNoWindow = $true
$start.RedirectStandardOutput = $true
$start.RedirectStandardError = $true
$start.StandardOutputEncoding = $utf8
$start.StandardErrorEncoding = $utf8
if ($env:PHOTOSYS_AI_BENCHMARK_ALBUM) {
    $album = (Resolve-Path -LiteralPath $env:PHOTOSYS_AI_BENCHMARK_ALBUM).Path
    $relative = [System.IO.Path]::GetRelativePath($album, $outputPath)
    if (![System.IO.Path]::IsPathRooted($relative) -and $relative -notmatch '^\.\.([\\/]|$)') {
        throw 'Choose an output directory outside the original album.'
    }
    $start.Environment['PHOTOSYS_AI_BENCHMARK_OUTPUT'] = $outputPath
}
if ($BaselineDirectory) {
    $baseline = (Resolve-Path -LiteralPath $BaselineDirectory).Path
    if ($baseline -eq $outputPath) { throw 'Choose a separate directory for the comparison.' }
    $reference = Get-Content -Raw -LiteralPath (Join-Path $baseline 'benchmark.log')
    if ($reference -notmatch '(?m)^test result: ok\. 1 passed;') {
        throw 'The baseline run did not complete successfully.'
    }
    if ($reference -notmatch '(?m)^trial \d+: .*fingerprint=([0-9a-f]{64})') {
        throw 'Missing index fingerprint in the baseline log.'
    }
    $start.Environment['PHOTOSYS_AI_BENCHMARK_EXPECTED_FINGERPRINT'] = $Matches[1]
    if ($env:PHOTOSYS_AI_BENCHMARK_ALBUM) {
        if ($reference -notmatch '(?m)^scan=.*manifest=([0-9a-f]{64})') {
            throw 'Missing real-album manifest in the baseline log.'
        }
        $start.Environment['PHOTOSYS_AI_BENCHMARK_EXPECTED_MANIFEST'] = $Matches[1]
    }
}

$log = [System.IO.StreamWriter]::new((Join-Path $outputPath 'benchmark.log'), $false, $utf8)
$samples = [System.IO.StreamWriter]::new((Join-Path $outputPath 'resources.csv'), $false, $utf8)
$log.AutoFlush = $true
$samples.AutoFlush = $true
# Keep the first six columns compatible. NVIDIA readings are device-wide. The
# Windows counters below sum the selected process's memory across adapters.
$samples.WriteLine('elapsed_seconds,index_trial,process_cpu_seconds,working_set_mib,gpu_percent,gpu_memory_mib,gpu_scope,process_gpu_dedicated_mib,process_gpu_shared_mib,phase')
$gpuCommand = Get-Command nvidia-smi -CommandType Application -ErrorAction SilentlyContinue
$processGpuCounters = $IsWindows -and (Get-Command Get-CimInstance -ErrorAction SilentlyContinue)
$culture = [Globalization.CultureInfo]::InvariantCulture
$trial = 0
$phase = 'startup'
$clock = [Diagnostics.Stopwatch]::StartNew()
$process = [Diagnostics.Process]::Start($start)
try {
    $line = $process.StandardOutput.ReadLineAsync()
    $errors = $process.StandardError.ReadToEndAsync()
    while ($null -ne $line -or !$process.HasExited) {
        while ($null -ne $line -and $line.IsCompleted) {
            $message = $line.GetAwaiter().GetResult()
            if ($null -eq $message) {
                $line = $null
                break
            }
            $log.WriteLine($message)
            Write-Output $message
            if ($message -match '^index_started trial=(\d+)$') {
                $trial = [int]$Matches[1]
                $phase = 'index'
            } elseif ($message -match '^index_finished trial=') {
                $trial = 0
                $phase = 'verify'
            } elseif ($message -match '^model_load_started ') {
                $phase = 'load'
            } elseif ($message -match '^model_load_and_warmup=') {
                $phase = 'ready'
            } elseif ($message -match '^idle_started ') {
                $phase = 'idle'
            } elseif ($message -match '^idle_released ') {
                $phase = 'released'
            }
            $line = $process.StandardOutput.ReadLineAsync()
        }
        if (!$process.HasExited) {
            $gpuSample = ',,'
            if ($gpuCommand) {
                $reading = & $gpuCommand.Source "--id=$GpuIndex" '--query-gpu=utilization.gpu,memory.used' '--format=csv,noheader,nounits'
                if ($reading -match '^\s*(\d+)\s*,\s*(\d+)\s*$') {
                    $gpuSample = "$($Matches[1]),$($Matches[2]),nvidia_card_$GpuIndex"
                }
            }
            $processGpuSample = ','
            if ($processGpuCounters) {
                try {
                    $instances = @(Get-CimInstance -ClassName Win32_PerfRawData_GPUPerformanceCounters_GPUProcessMemory `
                        -Filter "Name LIKE 'pid_$($process.Id)_luid_%'" -Property DedicatedUsage,SharedUsage -ErrorAction Stop)
                    if ($instances.Count -gt 0) {
                        $dedicated = ($instances | Measure-Object -Property DedicatedUsage -Sum).Sum
                        $shared = ($instances | Measure-Object -Property SharedUsage -Sum).Sum
                        $processGpuSample = [string]::Format($culture, '{0:F1},{1:F1}', $dedicated / 1MB, $shared / 1MB)
                    }
                } catch {
                    Write-Warning "GPU process counters unavailable. Process memory columns will be blank. $($_.Exception.Message)"
                    $processGpuCounters = $false
                }
            }
            try {
                $process.Refresh()
                $samples.WriteLine([string]::Format(
                    $culture, '{0:F3},{1},{2:F3},{3:F1},{4},{5},{6}',
                    $clock.Elapsed.TotalSeconds, $trial, $process.TotalProcessorTime.TotalSeconds,
                    $process.WorkingSet64 / 1MB, $gpuSample, $processGpuSample, $phase
                ))
            } catch [InvalidOperationException] {
                if (!$process.HasExited) { throw }
            }
            Start-Sleep -Milliseconds 350
        } elseif ($null -ne $line) {
            Start-Sleep -Milliseconds 10
        }
    }
    $stderr = $errors.GetAwaiter().GetResult()
    if ($stderr) {
        $log.WriteLine($stderr)
        Write-Output $stderr
    }
    exit $process.ExitCode
} finally {
    $process.Dispose()
    $samples.Dispose()
    $log.Dispose()
}
