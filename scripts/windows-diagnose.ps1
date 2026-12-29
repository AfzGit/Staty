<#
.SYNOPSIS
  Read-only Windows WMI/CIM sensor availability probe for Staty.

.DESCRIPTION
  Queries the WMI/CIM classes used by Staty's Windows collector and prints a
  single compact JSON report to stdout (UTF-8). Each query is isolated in
  try/catch so missing classes, unsupported namespaces or access denied errors
  are recorded per query instead of aborting the whole probe.

  Compatible with Windows PowerShell 5.1 (powershell.exe) and PowerShell 7+
  (pwsh). Uses only built-in CIM and NetAdapter cmdlets; no external modules.
  The probe is read-only (Get-CimInstance / Get-NetAdapter), never writes to
  WMI. No admin rights are assumed; the CI runner happens to run elevated, so
  a real laptop user may see fewer classes than CI reports.

.PARAMETER OutFile
  Optional path. When supplied, the same JSON report is also written there as
  UTF-8 without BOM (used by the CI workflow for the artifact upload).

.PARAMETER SampleLimit
  Maximum number of sample rows kept per query (default 2).

.NOTES
  Exit code is 0 when the report was produced (even if individual classes are
  missing) and 1 only on a fatal probe error or when OutFile could not be
  written.
#>
[CmdletBinding()]
param(
    [string]$OutFile = '',
    [int]$SampleLimit = 2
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

function Get-CimProbe {
    param(
        [Parameter(Mandatory = $true)][string]$Name,
        [Parameter(Mandatory = $true)][string]$Namespace,
        [Parameter(Mandatory = $true)][string]$ClassName,
        [Parameter(Mandatory = $true)][string[]]$Properties,
        [int]$Limit = 2
    )
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $entry = [ordered]@{
        name = $Name
        namespace = $Namespace
        'class' = $ClassName
        ok = $false
        available = $false
        item_count = 0
        elapsed_ms = 0
        samples = @()
        error = $null
    }
    try {
        # Full instances are retrieved (no -Property filter) and projected below,
        # so a renamed/missing property can never make the whole class query fail.
        $items = @(Get-CimInstance -Namespace $Namespace -ClassName $ClassName -ErrorAction Stop)
        $entry.ok = $true
        $entry.item_count = $items.Count
        $entry.available = ($items.Count -gt 0)
        $rows = New-Object 'System.Collections.Generic.List[object]'
        $take = [math]::Min($Limit, $items.Count)
        for ($i = 0; $i -lt $take; $i++) {
            $item = $items[$i]
            $row = [ordered]@{}
            foreach ($propName in $Properties) {
                $value = $null
                try { $value = $item.$propName } catch { $value = $null }
                if ($value -is [System.DateTime]) {
                    $value = $value.ToString('o')
                } elseif ($value -is [byte[]]) {
                    $value = [System.BitConverter]::ToString($value)
                }
                $row[$propName] = $value
            }
            [void]$rows.Add($row)
        }
        $entry.samples = @($rows.ToArray())
    } catch {
        $entry.error = $_.Exception.Message
    } finally {
        $sw.Stop()
        $entry.elapsed_ms = [math]::Round($sw.Elapsed.TotalMilliseconds, 1)
    }
    return $entry
}

function Get-NetAdapterProbe {
    param([int]$Limit = 2)
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $entry = [ordered]@{
        name = 'Get-NetAdapter'
        ok = $false
        available = $false
        item_count = 0
        elapsed_ms = 0
        samples = @()
        error = $null
    }
    try {
        $props = @('Name', 'InterfaceDescription', 'Status', 'LinkSpeed', 'MacAddress', 'ifIndex', 'Virtual', 'HardwareInterface')
        $adapters = @(Get-NetAdapter -ErrorAction Stop)
        $entry.ok = $true
        $entry.item_count = $adapters.Count
        $entry.available = ($adapters.Count -gt 0)
        $rows = New-Object 'System.Collections.Generic.List[object]'
        $take = [math]::Min($Limit, $adapters.Count)
        for ($i = 0; $i -lt $take; $i++) {
            $adapter = $adapters[$i]
            $row = [ordered]@{}
            foreach ($propName in $props) {
                $value = $null
                try { $value = $adapter.$propName } catch { $value = $null }
                if ($null -ne $value) { $value = $value.ToString() }
                $row[$propName] = $value
            }
            [void]$rows.Add($row)
        }
        $entry.samples = @($rows.ToArray())
    } catch {
        $entry.error = $_.Exception.Message
    } finally {
        $sw.Stop()
        $entry.elapsed_ms = [math]::Round($sw.Elapsed.TotalMilliseconds, 1)
    }
    return $entry
}

$isAdmin = $false
try {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object -TypeName Security.Principal.WindowsPrincipal -ArgumentList $identity
    $isAdmin = $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
} catch {
    $isAdmin = $false
}

$fatalError = $null
$report = $null
try {
    $queries = New-Object 'System.Collections.Generic.List[object]'

    [void]$queries.Add((Get-CimProbe -Name 'acpi_thermal_zone' -Namespace 'root/WMI' -ClassName 'MSAcpi_ThermalZoneTemperature' -Properties @('InstanceName', 'CurrentTemperature', 'ActiveTripPoint', 'CriticalTripPoint', 'Active') -Limit $SampleLimit))
    [void]$queries.Add((Get-CimProbe -Name 'temperature_probe' -Namespace 'root/cimv2' -ClassName 'Win32_TemperatureProbe' -Properties @('Name', 'DeviceID', 'CurrentReading', 'Accuracy', 'Active', 'Availability', 'Status') -Limit $SampleLimit))
    [void]$queries.Add((Get-CimProbe -Name 'thermal_zone_perf' -Namespace 'root/cimv2' -ClassName 'Win32_PerfFormattedData_Counters_ThermalZoneInformation' -Properties @('Name', 'Temperature', 'HighPrecisionTemperature', 'PercentPassiveLimit', 'ThrottleReasons') -Limit $SampleLimit))
    [void]$queries.Add((Get-CimProbe -Name 'fan' -Namespace 'root/cimv2' -ClassName 'Win32_Fan' -Properties @('Name', 'DeviceID', 'DesiredSpeed', 'ActiveCooling', 'VariableSpeed', 'Status') -Limit $SampleLimit))
    [void]$queries.Add((Get-CimProbe -Name 'voltage_probe' -Namespace 'root/cimv2' -ClassName 'Win32_VoltageProbe' -Properties @('Name', 'DeviceID', 'CurrentReading', 'Accuracy', 'Status') -Limit $SampleLimit))
    [void]$queries.Add((Get-CimProbe -Name 'battery' -Namespace 'root/cimv2' -ClassName 'Win32_Battery' -Properties @('Name', 'DeviceID', 'BatteryStatus', 'EstimatedChargeRemaining', 'DesignCapacity', 'FullChargeCapacity', 'EstimatedRunTime', 'Voltage', 'Chemistry', 'Status') -Limit $SampleLimit))
    [void]$queries.Add((Get-CimProbe -Name 'battery_static_data' -Namespace 'root/WMI' -ClassName 'BatteryStaticData' -Properties @('InstanceName', 'DesignedCapacity', 'DesignedVoltage', 'Chemistry', 'ManufactureDate', 'SerialNumber') -Limit $SampleLimit))
    [void]$queries.Add((Get-CimProbe -Name 'battery_full_charged_capacity' -Namespace 'root/WMI' -ClassName 'BatteryFullChargedCapacity' -Properties @('InstanceName', 'FullChargedCapacity') -Limit $SampleLimit))
    [void]$queries.Add((Get-CimProbe -Name 'battery_status' -Namespace 'root/WMI' -ClassName 'BatteryStatus' -Properties @('InstanceName', 'RemainingCapacity', 'Voltage', 'PowerState', 'Charging', 'Discharging', 'Rate') -Limit $SampleLimit))
    [void]$queries.Add((Get-CimProbe -Name 'battery_cycle_count' -Namespace 'root/WMI' -ClassName 'BatteryCycleCount' -Properties @('InstanceName', 'CycleCount') -Limit $SampleLimit))
    [void]$queries.Add((Get-CimProbe -Name 'disk_drive' -Namespace 'root/cimv2' -ClassName 'Win32_DiskDrive' -Properties @('DeviceID', 'Model', 'Size', 'InterfaceType', 'MediaType', 'SerialNumber', 'Status') -Limit $SampleLimit))
    [void]$queries.Add((Get-CimProbe -Name 'processor' -Namespace 'root/cimv2' -ClassName 'Win32_Processor' -Properties @('Name', 'NumberOfCores', 'NumberOfLogicalProcessors', 'MaxClockSpeed', 'CurrentClockSpeed') -Limit $SampleLimit))
    [void]$queries.Add((Get-CimProbe -Name 'operating_system' -Namespace 'root/cimv2' -ClassName 'Win32_OperatingSystem' -Properties @('Caption', 'Version', 'BuildNumber', 'OSArchitecture') -Limit $SampleLimit))
    [void]$queries.Add((Get-CimProbe -Name 'computer_system' -Namespace 'root/cimv2' -ClassName 'Win32_ComputerSystem' -Properties @('Manufacturer', 'Model', 'TotalPhysicalMemory') -Limit $SampleLimit))

    $netEntry = Get-NetAdapterProbe -Limit $SampleLimit

    $okCount = 0
    $availCount = 0
    $withData = New-Object 'System.Collections.Generic.List[object]'
    foreach ($q in $queries) {
        if ($q.ok) { $okCount++ }
        if ($q.available) {
            $availCount++
            [void]$withData.Add($q.name)
        }
    }

    $psEditionName = 'Desktop'
    if ($null -ne $PSVersionTable.PSEdition) { $psEditionName = [string]$PSVersionTable.PSEdition }

    $report = [ordered]@{
        schema_version = 1
        generated_at_utc = [DateTime]::UtcNow.ToString('o')
        hostname = $env:COMPUTERNAME
        is_admin = $isAdmin
        powershell_version = $PSVersionTable.PSVersion.ToString()
        powershell_edition = $psEditionName
        os_version = [Environment]::OSVersion.VersionString
        note = 'Read-only WMI/CIM availability probe for Staty sensor classes. Missing classes are normal on VMs/desktops; samples show at most the first rows.'
        queries = @($queries.ToArray())
        network_adapters = $netEntry
        summary = [ordered]@{
            query_count = $queries.Count
            queries_ok = $okCount
            queries_with_data = $availCount
            classes_with_data = @($withData.ToArray())
            network_adapters_ok = [bool]$netEntry.ok
            network_adapters_with_data = [bool]$netEntry.available
        }
    }
} catch {
    $fatalError = $_.Exception.Message
    $report = [ordered]@{
        schema_version = 1
        generated_at_utc = [DateTime]::UtcNow.ToString('o')
        hostname = $env:COMPUTERNAME
        is_admin = $isAdmin
        fatal_error = $fatalError
        queries = @()
        network_adapters = $null
        summary = [ordered]@{
            query_count = 0
            queries_ok = 0
            queries_with_data = 0
            classes_with_data = @()
            network_adapters_ok = $false
            network_adapters_with_data = $false
        }
    }
}

$json = ConvertTo-Json -InputObject $report -Depth 10 -Compress
$writeFailed = $false
if (-not [string]::IsNullOrWhiteSpace($OutFile)) {
    try {
        if ([System.IO.Path]::IsPathRooted($OutFile)) {
            $outPath = [System.IO.Path]::GetFullPath($OutFile)
        } else {
            $outPath = [System.IO.Path]::GetFullPath((Join-Path (Get-Location).Path $OutFile))
        }
        [System.IO.File]::WriteAllText($outPath, $json + [Environment]::NewLine, $utf8NoBom)
    } catch {
        $writeFailed = $true
        [Console]::Error.WriteLine("windows-diagnose: failed to write OutFile: $($_.Exception.Message)")
    }
}

# Emit exact UTF-8 bytes to stdout so redirected console output cannot mangle
# non-ASCII labels under Windows PowerShell 5.1.
$stdoutWritten = $false
try {
    $stdout = [Console]::OpenStandardOutput()
    $stdoutBytes = $utf8NoBom.GetBytes($json + [Environment]::NewLine)
    $stdout.Write($stdoutBytes, 0, $stdoutBytes.Length)
    $stdout.Flush()
    $stdoutWritten = $true
} catch {
    $stdoutWritten = $false
}
if (-not $stdoutWritten) {
    try { [Console]::Out.WriteLine($json) } catch { Write-Output $json }
}

if ($writeFailed -or $null -ne $fatalError) { exit 1 }
exit 0
