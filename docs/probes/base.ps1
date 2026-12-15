# flwrs base probe for Windows (Windows PowerShell 5.1 or PowerShell 7).
# Reports accelerators (CUDA) and devices (cameras, serial ports) in the
# probe format, version 1 (docs/probes.md). Every check is optional: what's
# missing is left out.

$ErrorActionPreference = 'SilentlyContinue'
$accelerators = [ordered]@{}
$devices = New-Object System.Collections.ArrayList
$warnings = New-Object System.Collections.ArrayList

# Accelerators.
$smi = Get-Command nvidia-smi -ErrorAction SilentlyContinue
if ($smi) {
    $header = & $smi.Source 2>$null | Out-String
    if ($header -match 'CUDA Version:\s*([0-9.]+)') { $accelerators['cuda'] = $Matches[1] }
    $gpus = @(& $smi.Source -L 2>$null | Where-Object { $_ -like 'GPU*' }).Count
    if ($gpus -gt 0) { $accelerators['nvidia-gpu'] = "$gpus" }
}

# Cameras: named as Windows' camera list shows them.
$cameras = Get-CimInstance Win32_PnPEntity |
    Where-Object { $_.PNPClass -in @('Camera', 'Image') -and $_.Status -eq 'OK' }
foreach ($c in $cameras) {
    [void]$devices.Add([ordered]@{ class = 'camera'; name = $c.Name; label = $c.PNPDeviceID })
}

# Serial ports: COM1, COM3, ...
try {
    foreach ($port in [System.IO.Ports.SerialPort]::GetPortNames() | Sort-Object -Unique) {
        $label = (Get-CimInstance Win32_PnPEntity |
            Where-Object { $_.Name -like "*($port)" } | Select-Object -First 1).Name
        if ($label) {
            [void]$devices.Add([ordered]@{ class = 'serial'; name = $port; label = $label })
        } else {
            [void]$devices.Add([ordered]@{ class = 'serial'; name = $port })
        }
    }
} catch {
    [void]$warnings.Add("serial ports: $($_.Exception.Message)")
}

$report = [ordered]@{
    version      = 1
    capabilities = [ordered]@{
        accelerators = $accelerators
        devices      = @($devices)
    }
    warnings     = @($warnings)
}
# -InputObject keeps one-element arrays as arrays in Windows PowerShell 5.1.
ConvertTo-Json -InputObject $report -Depth 6 -Compress
