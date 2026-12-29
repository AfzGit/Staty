<#
.SYNOPSIS
  Windows end-to-end smoke verification for a built Staty binary.

.DESCRIPTION
  Starts staty.exe in web mode, polls /api/healthz until it is ready, captures
  two /api/snapshot samples separated by a short CPU burn job, validates the
  snapshot contract and writes a JSON summary plus log tails.

  Artifacts written into -OutDir:
    windows-snapshot.json        raw sample 1 (/api/snapshot)
    windows-snapshot-2.json      raw sample 2 (/api/snapshot)
    windows-verify-summary.json  full verification report
    staty-out.log / staty-err.log  redirected process output

  Assertions are strict on definite bugs (health, JSON schema, timestamp,
  schema_version, CPU percentages and per-core count, usage+idle==100,
  WFP/LightWeight Filter pseudo interfaces, filesystems, processes, power
  object, frozen/stuck CPU readings) and report-only for hardware-dependent
  sensors (temperatures, fans, voltages, battery) that a windows-latest VM may
  not expose.

  Exit code 0 when every assertion passes, 1 otherwise.

.PARAMETER ExePath
  Path to the built staty.exe (default target\release\staty.exe).

.PARAMETER Bind
  Loopback host:port passed to --bind and used for HTTP requests.

.PARAMETER IntervalMs
  Sampling interval passed to --interval-ms (250..60000).

.PARAMETER OutDir
  Directory for snapshot/summary/log artifacts (default current directory).

.PARAMETER HealthTimeoutSec
  Maximum seconds to wait for /api/healthz status=ok (default 25).

.PARAMETER SettleSec
  Seconds to wait after health before sample 1 so periodic/asynchronous
  sensor probes can populate (default 8).

.PARAMETER SampleGapSec
  Seconds between sample 1 and sample 2 while the CPU burn job runs (default 4).

.PARAMETER CpuBurnSec
  Lifetime of the background CPU burn job in seconds (default 7).
#>
[CmdletBinding()]
param(
    [string]$ExePath = 'target\release\staty.exe',
    [string]$Bind = '127.0.0.1:18080',
    [int]$IntervalMs = 500,
    [string]$OutDir = '.',
    [int]$HealthTimeoutSec = 25,
    [int]$SettleSec = 8,
    [int]$SampleGapSec = 4,
    [int]$CpuBurnSec = 7
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
try {
    [Console]::OutputEncoding = $utf8NoBom
} catch {
    # No console handle (fully redirected stdout); files are still UTF-8.
}
$OutputEncoding = $utf8NoBom

$failures = New-Object 'System.Collections.Generic.List[string]'
$warnings = New-Object 'System.Collections.Generic.List[string]'

function Write-Failure {
    param([string]$Message)
    [void]$failures.Add($Message)
    Write-Host "ASSERT FAIL: $Message"
}

function Write-Note {
    param([string]$Message)
    [void]$warnings.Add($Message)
    Write-Host "WARN: $Message"
}

function Write-Info {
    param([string]$Message)
    Write-Host "INFO: $Message"
}

function Resolve-FullPath {
    param([string]$Path)
    if ([System.IO.Path]::IsPathRooted($Path)) {
        return [System.IO.Path]::GetFullPath($Path)
    }
    return [System.IO.Path]::GetFullPath((Join-Path (Get-Location).Path $Path))
}

function Get-Prop {
    param($Object, [string]$Name)
    if ($null -eq $Object) { return $null }
    $prop = $Object.PSObject.Properties[$Name]
    if ($null -eq $prop) { return $null }
    return $prop.Value
}

function Test-HasProp {
    param($Object, [string]$Name)
    if ($null -eq $Object) { return $false }
    return ($null -ne $Object.PSObject.Properties[$Name])
}

function Get-Items {
    param($Value)
    if ($null -eq $Value) { return }
    foreach ($item in @($Value)) {
        if ($null -ne $item) { $item }
    }
}

function ConvertTo-FiniteNumber {
    param($Value)
    if ($null -eq $Value) { return $null }
    if ($Value -is [bool] -or $Value -is [string]) { return $null }
    try {
        $d = [double]$Value
    } catch {
        return $null
    }
    if ([double]::IsNaN($d) -or [double]::IsInfinity($d)) { return $null }
    return $d
}

function Invoke-HttpGetText {
    param([string]$Url, [int]$TimeoutSec = 5)
    $resp = Invoke-WebRequest -Uri $Url -UseBasicParsing -TimeoutSec $TimeoutSec
    if ([int]$resp.StatusCode -ne 200) {
        throw "HTTP $($resp.StatusCode) from $Url"
    }
    $stream = $null
    try { $stream = $resp.RawContentStream } catch { $stream = $null }
    if ($null -ne $stream) {
        try {
            if ($stream.CanSeek) { $stream.Position = 0 }
            $ms = New-Object System.IO.MemoryStream
            $stream.CopyTo($ms)
            $bytes = $ms.ToArray()
            if ($bytes.Length -gt 0) {
                return $utf8NoBom.GetString($bytes)
            }
        } catch {
            # Fall back to the decoded Content property below.
        }
    }
    return [string]$resp.Content
}

function Test-ProcessExited {
    param($Process)
    if ($null -eq $Process) { return $true }
    try {
        $Process.Refresh()
        return [bool]$Process.HasExited
    } catch {
        return $true
    }
}

function Show-ProcessLogs {
    $pairs = @(
        @('stdout', $script:outLogPath),
        @('stderr', $script:errLogPath)
    )
    foreach ($pair in $pairs) {
        $label = $pair[0]
        $logPath = $pair[1]
        if (Test-Path -LiteralPath $logPath) {
            Write-Host "----- staty $label (tail) -----"
            $lines = @(Get-Content -LiteralPath $logPath -ErrorAction SilentlyContinue)
            if ($lines.Count -gt 0) {
                $tail = $lines
                if ($lines.Count -gt 120) {
                    $tail = $lines[($lines.Count - 120)..($lines.Count - 1)]
                }
                foreach ($line in $tail) { Write-Host $line }
            }
            Write-Host "----- end staty $label -----"
        }
    }
}

function Test-Snapshot {
    param($Snap, [string]$Tag)

    if ($null -eq $Snap) {
        Write-Failure "${Tag}: snapshot could not be loaded or parsed"
        return $null
    }

    $required = @('schema_version', 'timestamp', 'interval_ms', 'collection_ms', 'host', 'cpu', 'memory', 'temperatures', 'fans', 'voltages', 'power', 'filesystems', 'disks', 'network', 'processes')
    foreach ($key in $required) {
        if (-not (Test-HasProp $Snap $key)) {
            Write-Failure "${Tag}: missing required top-level key '$key'"
        }
    }

    if (Test-HasProp $Snap 'schema_version') {
        $schemaVersion = Get-Prop $Snap 'schema_version'
        if ($null -eq $schemaVersion -or "$schemaVersion" -ne '1') {
            Write-Failure "${Tag}: schema_version expected 1, got '$schemaVersion'"
        }
    }

    $ts = ConvertTo-FiniteNumber (Get-Prop $Snap 'timestamp')
    if ($null -eq $ts -or $ts -le 0) {
        Write-Failure ("${Tag}: timestamp must be a number > 0, got '{0}'" -f (Get-Prop $Snap 'timestamp'))
    }

    $hostObj = Get-Prop $Snap 'host'
    $logical = $null
    if ($null -eq $hostObj) {
        Write-Failure "${Tag}: host object is missing or null"
    } else {
        $logicalNum = ConvertTo-FiniteNumber (Get-Prop $hostObj 'logical_cpus')
        if ($null -eq $logicalNum -or $logicalNum -lt 1) {
            Write-Failure ("${Tag}: host.logical_cpus must be >= 1, got '{0}'" -f (Get-Prop $hostObj 'logical_cpus'))
        } else {
            $logical = [int]$logicalNum
        }
    }

    $usage = $null
    $idle = $null
    $user = $null
    $system = $null
    $allCoresHigh = $false
    $coreVals = New-Object 'System.Collections.Generic.List[double]'
    $coreFirst3 = New-Object 'System.Collections.Generic.List[object]'
    $coreCount = 0

    $cpu = Get-Prop $Snap 'cpu'
    if ($null -eq $cpu) {
        Write-Failure "${Tag}: cpu object is missing or null"
    } else {
        $usage = ConvertTo-FiniteNumber (Get-Prop $cpu 'usage_pct')
        $idle = ConvertTo-FiniteNumber (Get-Prop $cpu 'idle_pct')
        $user = ConvertTo-FiniteNumber (Get-Prop $cpu 'user_pct')
        $system = ConvertTo-FiniteNumber (Get-Prop $cpu 'system_pct')

        if ($null -eq $usage -or $usage -lt 0 -or $usage -gt 100) {
            Write-Failure ("${Tag}: cpu.usage_pct must be a number in 0..100, got '{0}'" -f (Get-Prop $cpu 'usage_pct'))
        }
        if ($null -eq $idle -or $idle -lt 0 -or $idle -gt 100) {
            Write-Failure ("${Tag}: cpu.idle_pct must be a number in 0..100, got '{0}'" -f (Get-Prop $cpu 'idle_pct'))
        }
        if ($null -eq $user -or $user -lt 0 -or $user -gt 100) {
            Write-Failure ("${Tag}: cpu.user_pct must be a number in 0..100, got '{0}'" -f (Get-Prop $cpu 'user_pct'))
        }
        if ($null -eq $system -or $system -lt 0 -or $system -gt 100) {
            Write-Failure ("${Tag}: cpu.system_pct must be a number in 0..100, got '{0}'" -f (Get-Prop $cpu 'system_pct'))
        }
        if ($null -ne $usage -and $null -ne $idle) {
            $sum = $usage + $idle
            if ([math]::Abs($sum - 100.0) -gt 0.5) {
                Write-Failure ("${Tag}: cpu.usage_pct + cpu.idle_pct = {0} (expected 100 +/- 0.5)" -f [math]::Round($sum, 4))
            }
        }
        if ($null -ne $user -and $null -ne $system -and $null -ne $idle) {
            $sum3 = $user + $system + $idle
            if ([math]::Abs($sum3 - 100.0) -gt 1.5) {
                Write-Note ("${Tag}: cpu user_pct + system_pct + idle_pct = {0} (expected about 100)" -f [math]::Round($sum3, 4))
            }
        }

        $cores = @(Get-Items (Get-Prop $cpu 'per_core'))
        $coreCount = $cores.Count
        if ($coreCount -lt 1) {
            Write-Failure "${Tag}: cpu.per_core is empty"
        }
        if ($null -ne $logical -and $coreCount -ne $logical) {
            Write-Failure "${Tag}: cpu.per_core count $coreCount != host.logical_cpus $logical"
        }
        $idx = 0
        foreach ($core in $cores) {
            $cu = ConvertTo-FiniteNumber (Get-Prop $core 'usage_pct')
            if ($null -eq $cu -or $cu -lt 0 -or $cu -gt 100) {
                Write-Failure ("${Tag}: cpu.per_core[{0}].usage_pct must be a number in 0..100, got '{1}'" -f $idx, (Get-Prop $core 'usage_pct'))
            } else {
                [void]$coreVals.Add($cu)
            }
            if ($idx -lt 3) {
                [void]$coreFirst3.Add([pscustomobject][ordered]@{
                    id = (Get-Prop $core 'id')
                    usage_pct = (Get-Prop $core 'usage_pct')
                })
            }
            $idx++
        }
        if ($coreVals.Count -gt 0 -and $coreVals.Count -eq $coreCount) {
            $allCoresHigh = $true
            foreach ($v in $coreVals) {
                if ($v -lt 99.9) { $allCoresHigh = $false; break }
            }
        }
    }

    $power = Get-Prop $Snap 'power'
    if ($null -eq $power) {
        Write-Failure "${Tag}: power object is missing or null"
    } else {
        if (-not (Test-HasProp $power 'battery_present')) {
            Write-Failure "${Tag}: power.battery_present is missing"
        } else {
            $batteryPresent = Get-Prop $power 'battery_present'
            if ($null -eq $batteryPresent -or -not ($batteryPresent -is [bool])) {
                Write-Failure ("${Tag}: power.battery_present must be a boolean, got '{0}'" -f $batteryPresent)
            }
        }
        if (-not (Test-HasProp $power 'batteries')) {
            Write-Failure "${Tag}: power.batteries is missing"
        }
    }

    $filesystems = @(Get-Items (Get-Prop $Snap 'filesystems'))
    if ($filesystems.Count -lt 1) {
        Write-Failure "${Tag}: filesystems must contain at least 1 entry"
    }

    $procs = Get-Prop $Snap 'processes'
    if ($null -eq $procs) {
        Write-Failure "${Tag}: processes object is missing or null"
    } else {
        $procTotal = ConvertTo-FiniteNumber (Get-Prop $procs 'total')
        if ($null -eq $procTotal -or $procTotal -lt 1) {
            Write-Failure ("${Tag}: processes.total must be >= 1, got '{0}'" -f (Get-Prop $procs 'total'))
        }
    }

    $net = Get-Prop $Snap 'network'
    if ($null -eq $net) {
        Write-Failure "${Tag}: network object is missing or null"
    } else {
        $interfaces = @(Get-Items (Get-Prop $net 'interfaces'))
        if ($interfaces.Count -eq 0) {
            Write-Note "${Tag}: network.interfaces is empty (no adapters reported)"
        }
        foreach ($iface in $interfaces) {
            $ifName = [string](Get-Prop $iface 'name')
            if ($ifName -match '(?i)wfp|light\s*weight\s*filter') {
                Write-Failure "${Tag}: pseudo network interface leaked into snapshot: '$ifName'"
            } elseif ($ifName -match '(?i)qos|packet scheduler|native wifi filter') {
                Write-Note "${Tag}: suspicious pseudo-looking network interface name: '$ifName'"
            }
        }
    }

    $minCore = $null
    $maxCore = $null
    if ($coreVals.Count -gt 0) {
        $measured = $coreVals | Measure-Object -Minimum -Maximum
        $minCore = [math]::Round([double]$measured.Minimum, 4)
        $maxCore = [math]::Round([double]$measured.Maximum, 4)
    }

    return [pscustomobject]@{
        Timestamp = $ts
        Usage = $usage
        User = $user
        System = $system
        Idle = $idle
        CoreCount = $coreCount
        Cores = @($coreVals.ToArray())
        CoresFirst3 = @($coreFirst3.ToArray())
        AllCoresHigh = $allCoresHigh
        MinCore = $minCore
        MaxCore = $maxCore
    }
}

function Get-SnapshotSummary {
    param($Snap)
    if ($null -eq $Snap) { return $null }

    $hostObj = Get-Prop $Snap 'host'
    $cpu = Get-Prop $Snap 'cpu'
    $mem = Get-Prop $Snap 'memory'
    $power = Get-Prop $Snap 'power'
    $procs = Get-Prop $Snap 'processes'
    $net = Get-Prop $Snap 'network'

    $coreRows = New-Object 'System.Collections.Generic.List[object]'
    $coreIndex = 0
    foreach ($c in @(Get-Items (Get-Prop $cpu 'per_core'))) {
        if ($coreIndex -lt 3) {
            [void]$coreRows.Add([ordered]@{
                id = (Get-Prop $c 'id')
                usage_pct = (Get-Prop $c 'usage_pct')
            })
        }
        $coreIndex++
    }

    $tempRows = New-Object 'System.Collections.Generic.List[object]'
    foreach ($t in @(Get-Items (Get-Prop $Snap 'temperatures'))) {
        [void]$tempRows.Add([ordered]@{
            label = (Get-Prop $t 'label')
            source = (Get-Prop $t 'source')
            current_c = (Get-Prop $t 'current_c')
        })
    }

    $fanRows = New-Object 'System.Collections.Generic.List[object]'
    foreach ($f in @(Get-Items (Get-Prop $Snap 'fans'))) {
        [void]$fanRows.Add([ordered]@{
            label = (Get-Prop $f 'label')
            source = (Get-Prop $f 'source')
            rpm = (Get-Prop $f 'rpm')
        })
    }

    $voltRows = New-Object 'System.Collections.Generic.List[object]'
    foreach ($v in @(Get-Items (Get-Prop $Snap 'voltages'))) {
        [void]$voltRows.Add([ordered]@{
            label = (Get-Prop $v 'label')
            source = (Get-Prop $v 'source')
            volts = (Get-Prop $v 'volts')
        })
    }

    $batRows = New-Object 'System.Collections.Generic.List[object]'
    foreach ($b in @(Get-Items (Get-Prop $power 'batteries'))) {
        [void]$batRows.Add([ordered]@{
            name = (Get-Prop $b 'name')
            status = (Get-Prop $b 'status')
            capacity_pct = (Get-Prop $b 'capacity_pct')
            energy_now_wh = (Get-Prop $b 'energy_now_wh')
            energy_full_wh = (Get-Prop $b 'energy_full_wh')
            energy_full_design_wh = (Get-Prop $b 'energy_full_design_wh')
            power_w = (Get-Prop $b 'power_w')
            voltage_v = (Get-Prop $b 'voltage_v')
            cycle_count = (Get-Prop $b 'cycle_count')
            health_pct = (Get-Prop $b 'health_pct')
            time_remaining_secs = (Get-Prop $b 'time_remaining_secs')
        })
    }

    $powerSensorRows = New-Object 'System.Collections.Generic.List[object]'
    foreach ($ps in @(Get-Items (Get-Prop $power 'sensors'))) {
        [void]$powerSensorRows.Add([ordered]@{
            label = (Get-Prop $ps 'label')
            source = (Get-Prop $ps 'source')
            watts = (Get-Prop $ps 'watts')
        })
    }

    $fsRows = New-Object 'System.Collections.Generic.List[object]'
    foreach ($fs in @(Get-Items (Get-Prop $Snap 'filesystems'))) {
        [void]$fsRows.Add([ordered]@{
            mount_point = (Get-Prop $fs 'mount_point')
            device = (Get-Prop $fs 'device')
            fs_type = (Get-Prop $fs 'fs_type')
            total_bytes = (Get-Prop $fs 'total_bytes')
            used_pct = (Get-Prop $fs 'used_pct')
        })
    }

    $diskRows = New-Object 'System.Collections.Generic.List[object]'
    foreach ($d in @(Get-Items (Get-Prop $Snap 'disks'))) {
        [void]$diskRows.Add([ordered]@{
            name = (Get-Prop $d 'name')
            model = (Get-Prop $d 'model')
            size_bytes = (Get-Prop $d 'size_bytes')
            rotational = (Get-Prop $d 'rotational')
            temperature_c = (Get-Prop $d 'temperature_c')
        })
    }

    $ifRows = New-Object 'System.Collections.Generic.List[object]'
    $suspiciousIf = New-Object 'System.Collections.Generic.List[object]'
    foreach ($n in @(Get-Items (Get-Prop $net 'interfaces'))) {
        $ifName = [string](Get-Prop $n 'name')
        [void]$ifRows.Add([ordered]@{
            name = $ifName
            operstate = (Get-Prop $n 'operstate')
            speed_mbps = (Get-Prop $n 'speed_mbps')
            wireless = (Get-Prop $n 'wireless')
            rx_bytes_per_s = (Get-Prop $n 'rx_bytes_per_s')
            tx_bytes_per_s = (Get-Prop $n 'tx_bytes_per_s')
        })
        if ($ifName -match '(?i)wfp|light\s*weight\s*filter|qos|packet scheduler|native wifi filter') {
            [void]$suspiciousIf.Add($ifName)
        }
    }

    $topCpuCount = @(Get-Items (Get-Prop $procs 'top_cpu')).Count
    $topMemCount = @(Get-Items (Get-Prop $procs 'top_mem')).Count

    return [ordered]@{
        schema_version = (Get-Prop $Snap 'schema_version')
        timestamp = (Get-Prop $Snap 'timestamp')
        interval_ms = (Get-Prop $Snap 'interval_ms')
        collection_ms = (Get-Prop $Snap 'collection_ms')
        host = [ordered]@{
            hostname = (Get-Prop $hostObj 'hostname')
            os_name = (Get-Prop $hostObj 'os_name')
            kernel_version = (Get-Prop $hostObj 'kernel_version')
            architecture = (Get-Prop $hostObj 'architecture')
            cpu_model = (Get-Prop $hostObj 'cpu_model')
            logical_cpus = (Get-Prop $hostObj 'logical_cpus')
            uptime_secs = (Get-Prop $hostObj 'uptime_secs')
            load_avg = (Get-Prop $hostObj 'load_avg')
        }
        cpu = [ordered]@{
            usage_pct = (Get-Prop $cpu 'usage_pct')
            user_pct = (Get-Prop $cpu 'user_pct')
            system_pct = (Get-Prop $cpu 'system_pct')
            iowait_pct = (Get-Prop $cpu 'iowait_pct')
            irq_pct = (Get-Prop $cpu 'irq_pct')
            softirq_pct = (Get-Prop $cpu 'softirq_pct')
            steal_pct = (Get-Prop $cpu 'steal_pct')
            idle_pct = (Get-Prop $cpu 'idle_pct')
            frequency_mhz = (Get-Prop $cpu 'frequency_mhz')
            temperature_c = (Get-Prop $cpu 'temperature_c')
            per_core_count = $coreIndex
            per_core_first3 = @($coreRows.ToArray())
        }
        memory = [ordered]@{
            total_bytes = (Get-Prop $mem 'total_bytes')
            used_bytes = (Get-Prop $mem 'used_bytes')
            available_bytes = (Get-Prop $mem 'available_bytes')
            used_pct = (Get-Prop $mem 'used_pct')
            swap_total_bytes = (Get-Prop $mem 'swap_total_bytes')
            swap_used_bytes = (Get-Prop $mem 'swap_used_bytes')
        }
        temperatures = [ordered]@{
            item_count = $tempRows.Count
            items = @($tempRows.ToArray())
        }
        fans = [ordered]@{
            item_count = $fanRows.Count
            items = @($fanRows.ToArray())
        }
        voltages = [ordered]@{
            item_count = $voltRows.Count
            items = @($voltRows.ToArray())
        }
        power = [ordered]@{
            ac_online = (Get-Prop $power 'ac_online')
            battery_present = (Get-Prop $power 'battery_present')
            battery_pct = (Get-Prop $power 'battery_pct')
            battery_status = (Get-Prop $power 'battery_status')
            batteries_count = $batRows.Count
            batteries = @($batRows.ToArray())
            power_draw_w = (Get-Prop $power 'power_draw_w')
            power_source = (Get-Prop $power 'power_source')
            sensors_count = $powerSensorRows.Count
            sensors = @($powerSensorRows.ToArray())
        }
        filesystems = [ordered]@{
            item_count = $fsRows.Count
            items = @($fsRows.ToArray())
        }
        disks = [ordered]@{
            item_count = $diskRows.Count
            items = @($diskRows.ToArray())
        }
        network = [ordered]@{
            rx_bytes_per_s = (Get-Prop $net 'rx_bytes_per_s')
            tx_bytes_per_s = (Get-Prop $net 'tx_bytes_per_s')
            interfaces_count = $ifRows.Count
            interfaces = @($ifRows.ToArray())
            suspicious_interface_names = @($suspiciousIf.ToArray())
        }
        processes = [ordered]@{
            total = (Get-Prop $procs 'total')
            running = (Get-Prop $procs 'running')
            sleeping = (Get-Prop $procs 'sleeping')
            threads = (Get-Prop $procs 'threads')
            top_cpu_count = $topCpuCount
            top_mem_count = $topMemCount
        }
    }
}

$outDirFull = Resolve-FullPath $OutDir
if (-not (Test-Path -LiteralPath $outDirFull -PathType Container)) {
    New-Item -ItemType Directory -Force -Path $outDirFull | Out-Null
}
$exeFull = Resolve-FullPath $ExePath
$snapshotPath = Join-Path $outDirFull 'windows-snapshot.json'
$snapshot2Path = Join-Path $outDirFull 'windows-snapshot-2.json'
$summaryPath = Join-Path $outDirFull 'windows-verify-summary.json'
$outLogPath = Join-Path $outDirFull 'staty-out.log'
$errLogPath = Join-Path $outDirFull 'staty-err.log'

foreach ($artifactPath in @($snapshotPath, $snapshot2Path, $summaryPath, $outLogPath, $errLogPath)) {
    if (Test-Path -LiteralPath $artifactPath) {
        Remove-Item -LiteralPath $artifactPath -Force -ErrorAction SilentlyContinue
    }
}

$baseUrl = "http://$Bind"
$proc = $null
$burnJob = $null
$health = $null
$healthOk = $false
$healthText = ''
$snap1 = $null
$snap2 = $null
$raw1 = ''
$raw2 = ''
$exitedBeforeCleanup = $false
$exitCodeBeforeCleanup = $null
$burnActiveAtSample2 = $false
$burnStateAtSample2 = $null

Write-Info "exe: $exeFull"
Write-Info "bind: $Bind  interval_ms: $IntervalMs  out_dir: $outDirFull"

try {
    if (-not (Test-Path -LiteralPath $exeFull -PathType Leaf)) {
        Write-Failure "built binary not found: $exeFull"
    } else {
        $argList = @('--bind', $Bind, '--interval-ms', [string]$IntervalMs)
        Write-Info "starting: $exeFull $($argList -join ' ')"
        $proc = Start-Process -FilePath $exeFull -ArgumentList $argList -PassThru -RedirectStandardOutput $outLogPath -RedirectStandardError $errLogPath -WindowStyle Hidden
        Write-Info "started staty.exe pid=$($proc.Id)"

        $deadline = (Get-Date).AddSeconds($HealthTimeoutSec)
        while ((Get-Date) -lt $deadline) {
            if (Test-ProcessExited $proc) { break }
            try {
                $candidateText = Invoke-HttpGetText -Url "$baseUrl/api/healthz" -TimeoutSec 2
                $candidate = $candidateText | ConvertFrom-Json
                if ($null -ne $candidate -and (Get-Prop $candidate 'status') -eq 'ok') {
                    $health = $candidate
                    $healthOk = $true
                    $healthText = $candidateText
                    break
                }
            } catch {
                # Server not listening yet; keep polling until deadline.
            }
            Start-Sleep -Milliseconds 500
        }

        if (Test-ProcessExited $proc) {
            Write-Failure ("staty.exe exited before becoming healthy (exit code {0})" -f $proc.ExitCode)
            Show-ProcessLogs
        } elseif (-not $healthOk) {
            Write-Failure "/api/healthz did not return status=ok within ${HealthTimeoutSec}s"
            Show-ProcessLogs
        } else {
            Write-Info "health ok: $($healthText.Trim())"
            Write-Info "settling ${SettleSec}s for periodic snapshots and background sensor probes"
            Start-Sleep -Seconds $SettleSec

            $snapDeadline = (Get-Date).AddSeconds(10)
            while ((Get-Date) -lt $snapDeadline) {
                if (Test-ProcessExited $proc) { break }
                try {
                    $probeText = Invoke-HttpGetText -Url "$baseUrl/api/snapshot" -TimeoutSec 5
                    $probe = $probeText | ConvertFrom-Json
                    $probeTs = ConvertTo-FiniteNumber (Get-Prop $probe 'timestamp')
                    if ($null -ne $probeTs -and $probeTs -gt 0) { break }
                } catch {
                    # Keep waiting for a populated first snapshot.
                }
                Start-Sleep -Milliseconds 500
            }

            if (Test-ProcessExited $proc) {
                Write-Failure ("staty.exe exited while waiting for first snapshot (exit code {0})" -f $proc.ExitCode)
                Show-ProcessLogs
            } else {
                # Sample 1
                try {
                    $raw1 = Invoke-HttpGetText -Url "$baseUrl/api/snapshot" -TimeoutSec 10
                    if ([string]::IsNullOrWhiteSpace($raw1)) {
                        Write-Failure "sample 1: /api/snapshot returned an empty body"
                    } else {
                        [System.IO.File]::WriteAllText($snapshotPath, $raw1, $utf8NoBom)
                        $snap1 = $raw1 | ConvertFrom-Json
                        Write-Info "sample 1 captured ($($raw1.Length) chars)"
                    }
                } catch {
                    Write-Failure "sample 1: failed to fetch/parse /api/snapshot: $($_.Exception.Message)"
                }

                # Light CPU activity between samples.
                try {
                    $burnJob = Start-Job -ScriptBlock {
                        param($Seconds)
                        $x = 1
                        $end = (Get-Date).AddSeconds($Seconds)
                        while ((Get-Date) -lt $end) {
                            for ($i = 0; $i -lt 50000; $i++) {
                                $x = (($x * 3) % 7)
                            }
                        }
                    } -ArgumentList $CpuBurnSec
                    # Wait (bounded) until the job is actually running so sample 2
                    # falls inside the burn window; do not Wait-Job for completion.
                    $burnStartDeadline = (Get-Date).AddSeconds(3)
                    while ((Get-Date) -lt $burnStartDeadline) {
                        $probeJob = Get-Job -Id $burnJob.Id -ErrorAction SilentlyContinue
                        if ($null -ne $probeJob -and [string]$probeJob.State -eq 'Running') { break }
                        Start-Sleep -Milliseconds 100
                    }
                    Write-Info "started CPU burn job (id=$($burnJob.Id), state=$((Get-Job -Id $burnJob.Id).State), ${CpuBurnSec}s); waiting ${SampleGapSec}s before sample 2"
                } catch {
                    Write-Note "could not start CPU burn job: $($_.Exception.Message)"
                }
                Start-Sleep -Seconds $SampleGapSec
                if ($null -ne $burnJob) {
                    $liveJob = Get-Job -Id $burnJob.Id -ErrorAction SilentlyContinue
                    if ($null -ne $liveJob) {
                        $burnStateAtSample2 = [string]$liveJob.State
                        $burnActiveAtSample2 = ($burnStateAtSample2 -eq 'Running')
                    } else {
                        $burnStateAtSample2 = 'Missing'
                    }
                }

                if (Test-ProcessExited $proc) {
                    Write-Failure ("staty.exe exited during snapshot collection (exit code {0})" -f $proc.ExitCode)
                    Show-ProcessLogs
                } else {
                    # Sample 2
                    try {
                        $raw2 = Invoke-HttpGetText -Url "$baseUrl/api/snapshot" -TimeoutSec 10
                        if ([string]::IsNullOrWhiteSpace($raw2)) {
                            Write-Failure "sample 2: /api/snapshot returned an empty body"
                        } else {
                            [System.IO.File]::WriteAllText($snapshot2Path, $raw2, $utf8NoBom)
                            $snap2 = $raw2 | ConvertFrom-Json
                            Write-Info "sample 2 captured ($($raw2.Length) chars)"
                        }
                    } catch {
                        Write-Failure "sample 2: failed to fetch/parse /api/snapshot: $($_.Exception.Message)"
                    }
                }
            }
        }
    }
} catch {
    Write-Failure "unexpected error: $($_.Exception.Message)"
} finally {
    if ($null -ne $burnJob) {
        try { Stop-Job -Job $burnJob -ErrorAction SilentlyContinue } catch { }
        try { Remove-Job -Job $burnJob -Force -ErrorAction SilentlyContinue } catch { }
    }
    if ($null -ne $proc) {
        try {
            $proc.Refresh()
            $exitedBeforeCleanup = [bool]$proc.HasExited
            if ($exitedBeforeCleanup) {
                $exitCodeBeforeCleanup = $proc.ExitCode
            } else {
                Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
                try { [void]$proc.WaitForExit(5000) } catch { }
            }
        } catch { }
    }
}

Write-Host ''
Write-Host '===== Staty Windows verify ====='
if ($healthOk) {
    Write-Info ("health: status={0} service={1} version={2}" -f (Get-Prop $health 'status'), (Get-Prop $health 'service'), (Get-Prop $health 'version'))
}

$a1 = $null
$a2 = $null
if ($healthOk) {
    $a1 = Test-Snapshot -Snap $snap1 -Tag 'sample 1'
    $a2 = Test-Snapshot -Snap $snap2 -Tag 'sample 2'
}

$changed = $false
$bothHigh = $false
$allCoresHighBoth = $false
$allZeroBoth = $false
$burnNoChange = $false

if ($null -ne $a1 -and $null -ne $a2) {
    if ($null -ne $a1.Timestamp -and $null -ne $a2.Timestamp -and $a2.Timestamp -le $a1.Timestamp) {
        Write-Failure ("snapshot timestamp did not advance between samples ({0} -> {1})" -f $a1.Timestamp, $a2.Timestamp)
    }
    if ($null -ne $a1.Usage -and $null -ne $a2.Usage) {
        if ($a1.Usage -ge 99.9 -and $a2.Usage -ge 99.9) {
            $bothHigh = $true
            Write-Failure ("CPU stuck near 100%: usage_pct={0} (sample 1) and {1} (sample 2)" -f $a1.Usage, $a2.Usage)
        }
        if ([math]::Abs($a1.Usage - $a2.Usage) -gt 0.005) { $changed = $true }

        if ($a1.Usage -le 0.01 -and $a2.Usage -le 0.01) {
            $allZeroBoth = $true
            foreach ($c in $a1.Cores) {
                if ($c -gt 0.01) { $allZeroBoth = $false; break }
            }
            if ($allZeroBoth) {
                foreach ($c in $a2.Cores) {
                    if ($c -gt 0.01) { $allZeroBoth = $false; break }
                }
            }
        }
    }
    if ($a1.AllCoresHigh -and $a2.AllCoresHigh) {
        $allCoresHighBoth = $true
        Write-Failure 'CPU stuck near 100%: every per-core usage_pct >= 99.9 in both samples'
    }
    if ($a1.Cores.Count -eq $a2.Cores.Count -and $a1.Cores.Count -gt 0) {
        for ($i = 0; $i -lt $a1.Cores.Count; $i++) {
            if ([math]::Abs($a1.Cores[$i] - $a2.Cores[$i]) -gt 0.005) { $changed = $true; break }
        }
    }
    if ($burnActiveAtSample2 -and -not $changed) {
        $burnNoChange = $true
        Write-Failure ("CPU readings did not change between samples while the CPU burn job was running (usage_pct {0} -> {1}; sampler frozen?)" -f $a1.Usage, $a2.Usage)
    }
    if ($burnActiveAtSample2 -and $allZeroBoth) {
        Write-Failure 'CPU usage was 0 across both samples and all cores while the CPU burn job was running (Windows CPU sampler broken?)'
    }
}

$sum1 = $null
$sum2 = $null
$preferredSnap = $null
$preferredSummary = $null
if ($null -ne $snap1) { $sum1 = Get-SnapshotSummary $snap1 }
if ($null -ne $snap2) { $sum2 = Get-SnapshotSummary $snap2 }
if ($null -ne $snap2) {
    $preferredSnap = $snap2
    $preferredSummary = $sum2
} elseif ($null -ne $snap1) {
    $preferredSnap = $snap1
    $preferredSummary = $sum1
}

if ($null -ne $preferredSummary) {
    if ($preferredSummary.temperatures.item_count -eq 0) {
        Write-Note 'snapshot.temperatures is empty (expected on a windows-latest VM without thermal sensors; validate on real laptop hardware)'
    }
    if ($preferredSummary.fans.item_count -eq 0) {
        Write-Note 'snapshot.fans is empty (expected on a windows-latest VM without fan sensors; validate on real laptop hardware)'
    }
    if ($preferredSummary.voltages.item_count -eq 0) {
        Write-Note 'snapshot.voltages is empty (expected on a windows-latest VM without voltage probes; validate on real laptop hardware)'
    }
    if (-not $preferredSummary.power.battery_present) {
        Write-Note 'snapshot.power.battery_present is false (expected on a windows-latest VM without a battery)'
    }
    if ($preferredSummary.disks.item_count -eq 0) {
        Write-Note 'snapshot.disks is empty'
    } else {
        $missingModel = New-Object 'System.Collections.Generic.List[object]'
        foreach ($d in @(Get-Items (Get-Prop $preferredSnap 'disks'))) {
            $model = [string](Get-Prop $d 'model')
            if ([string]::IsNullOrWhiteSpace($model)) {
                [void]$missingModel.Add([string](Get-Prop $d 'name'))
            }
        }
        if ($missingModel.Count -gt 0) {
            Write-Note ("disk(s) reported without model: {0}" -f ($missingModel.ToArray() -join ', '))
        }
    }
}

$cpuBehavior = [ordered]@{
    changed_between_samples = $changed
    burn_job_active_at_sample_2 = $burnActiveAtSample2
    burn_job_state_at_sample_2 = $burnStateAtSample2
    all_cores_ge_99_9_in_both_samples = $allCoresHighBoth
    all_zero_in_both_samples = $allZeroBoth
    cpu_stuck_both_samples = $bothHigh
    burn_no_change_assertion_failed = $burnNoChange
    sample_1 = $null
    sample_2 = $null
}
if ($null -ne $a1) {
    $cpuBehavior['sample_1'] = [ordered]@{
        timestamp = $a1.Timestamp
        usage_pct = $a1.Usage
        user_pct = $a1.User
        system_pct = $a1.System
        idle_pct = $a1.Idle
        per_core_count = $a1.CoreCount
        per_core_first3 = @($a1.CoresFirst3)
        per_core_min = $a1.MinCore
        per_core_max = $a1.MaxCore
        all_cores_ge_99_9 = $a1.AllCoresHigh
    }
}
if ($null -ne $a2) {
    $cpuBehavior['sample_2'] = [ordered]@{
        timestamp = $a2.Timestamp
        usage_pct = $a2.Usage
        user_pct = $a2.User
        system_pct = $a2.System
        idle_pct = $a2.Idle
        per_core_count = $a2.CoreCount
        per_core_first3 = @($a2.CoresFirst3)
        per_core_min = $a2.MinCore
        per_core_max = $a2.MaxCore
        all_cores_ge_99_9 = $a2.AllCoresHigh
    }
}

$pidValue = $null
if ($null -ne $proc) { $pidValue = $proc.Id }

$summary = [ordered]@{
    schema_version = 1
    generated_at_utc = [DateTime]::UtcNow.ToString('o')
    exe = $exeFull
    bind = $Bind
    interval_ms = $IntervalMs
    passed = ($failures.Count -eq 0)
    failures = @($failures.ToArray())
    warnings = @($warnings.ToArray())
    health = [ordered]@{
        ok = $healthOk
        status = (Get-Prop $health 'status')
        service = (Get-Prop $health 'service')
        version = (Get-Prop $health 'version')
    }
    cpu_behavior = $cpuBehavior
    snapshot = $preferredSummary
    snapshots = [ordered]@{
        sample_1 = $sum1
        sample_2 = $sum2
    }
    process = [ordered]@{
        pid = $pidValue
        exited_before_cleanup = $exitedBeforeCleanup
        exit_code_before_cleanup = $exitCodeBeforeCleanup
    }
}

$summaryWriteError = $null
try {
    $summaryJson = ConvertTo-Json -InputObject $summary -Depth 14
    [System.IO.File]::WriteAllText($summaryPath, $summaryJson + [Environment]::NewLine, $utf8NoBom)
} catch {
    $summaryWriteError = $_.Exception.Message
}
if ($null -ne $summaryWriteError) {
    Write-Failure "failed to write summary JSON: $summaryWriteError"
    $summary['passed'] = $false
    $summary['failures'] = @($failures.ToArray())
}

if ($null -ne $preferredSummary) {
    Write-Host ''
    Write-Host '===== Snapshot summary (latest sample) ====='
    Write-Host (ConvertTo-Json -InputObject $preferredSummary -Depth 12)
}
Write-Host ''
Write-Host '===== CPU behavior ====='
Write-Host (ConvertTo-Json -InputObject $cpuBehavior -Depth 8)
Write-Host ''
Write-Host '===== Process logs ====='
Show-ProcessLogs
Write-Host ''
Write-Host '===== Failures / warnings ====='
if ($failures.Count -eq 0) {
    Write-Host 'failures: none'
} else {
    foreach ($f in $failures) { Write-Host "FAIL: $f" }
}
if ($warnings.Count -eq 0) {
    Write-Host 'warnings: none'
} else {
    foreach ($w in $warnings) { Write-Host "WARN: $w" }
}
Write-Host "summary written to: $summaryPath"

$exitCode = 0
if ($failures.Count -gt 0) { $exitCode = 1 }
if ($exitCode -eq 0) {
    Write-Host 'RESULT: PASS'
} else {
    Write-Host "RESULT: FAIL ($($failures.Count) assertion failure(s))"
}
exit $exitCode
