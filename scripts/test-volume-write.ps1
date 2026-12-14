# Windows CI only. Never accept a disk number, device path or mountpoint from the caller.
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows') {
    throw 'Run only in the Windows fixture job'
}
$source = (Resolve-Path 'fixtures/partition.vhd').Path
$work = New-Item -ItemType Directory -Path (Join-Path $env:RUNNER_TEMP ([guid]::NewGuid().ToString()))
$vhd = Join-Path $work.FullName 'scratch.vhd'
Copy-Item -LiteralPath $source -Destination $vhd
$point = Join-Path $work.FullName 'mount'
$hash = (Get-FileHash -LiteralPath $vhd).Hash
$attached = $false
try {
    Mount-DiskImage -ImagePath $vhd -Access ReadWrite -NoDriveLetter | Out-Null
    $attached = $true
    $image = Get-DiskImage -ImagePath $vhd
    $disk = $image | Get-Disk
    if (!$image.Attached -or $image.ImagePath -ne $vhd -or $disk.Count -ne 1 -or
        $image.DevicePath -ne "\\.\PhysicalDrive$($disk.Number)" -or $disk.IsBoot -or $disk.IsSystem -or
        $disk.IsOffline -or $disk.IsReadOnly -or $disk.Size -ne 258MB -or $disk.PartitionStyle -ne 'MBR') {
        throw 'The attached disk is not the disposable writable VHD'
    }
    $partition = $disk | Get-Partition
    if ($partition.Count -ne 1 -or $partition.DiskNumber -ne $disk.Number -or $partition.PartitionNumber -ne 1 -or
        $partition.Size -ne 256MB -or $partition.Offset -ne 1MB -or $partition.IsBoot -or $partition.IsSystem) {
        throw 'Unexpected virtual partition identity or geometry'
    }
    $paths = @($partition.AccessPaths | Where-Object { $_ -match '^\\\\\?\\Volume\{[0-9a-f-]{36}\}\\$' })
    if ($paths.Count -ne 1) { throw 'Expected a single virtual volume GUID' }
    $volume = $paths[0].TrimEnd('\')
    & target/debug/btrfs-conformance.exe check-members $volume
    if ($LASTEXITCODE) { throw 'Unexpected initial virtual volume contents' }

    $start = [System.Diagnostics.ProcessStartInfo]::new((Resolve-Path 'target/debug/btrfs-winfsp.exe').Path)
    $start.UseShellExecute = $false
    $start.RedirectStandardInput = $true
    foreach ($arg in @('--write', $volume, $point)) { $start.ArgumentList.Add($arg) }
    $server = [System.Diagnostics.Process]::Start($start)
    try {
        $file = Join-Path $point 'hello.txt'
        $deadline = [DateTime]::UtcNow.AddSeconds(20)
        while (![IO.File]::Exists($file)) {
            if ($server.HasExited -or [DateTime]::UtcNow -ge $deadline) { throw 'Virtual volume mount failed' }
            Start-Sleep -Milliseconds 100
        }
        $original = [IO.File]::ReadAllBytes($file)
        if ([Text.Encoding]::UTF8.GetString($original) -cne "Hello, Btrfs!`n") { throw 'Wrong mounted fixture' }
        $stream = [IO.File]::Open($file, [IO.FileMode]::Open, [IO.FileAccess]::ReadWrite)
        try {
            $stream.WriteByte(88)
            $stream.Flush($true)
            $stream.Position = 0
            if ($stream.ReadByte() -ne 88) { throw 'Committed byte not visible' }
            $stream.Position = 0
            $stream.WriteByte($original[0])
            $stream.Flush($true)
        } finally { $stream.Dispose() }
    } finally {
        $server.StandardInput.Close()
        if (!$server.WaitForExit(30000)) { $server.Kill(); throw 'Unmount timed out' }
        if ($server.ExitCode) { throw "WinFsp failed: $($server.ExitCode)" }
    }
    & target/debug/btrfs-conformance.exe check-members $volume
    if ($LASTEXITCODE) { throw 'Virtual volume did not reopen cleanly' }
} finally {
    if ($attached) { Dismount-DiskImage -ImagePath $vhd }
}
if ((Get-FileHash -LiteralPath $vhd).Hash -eq $hash) { throw 'No new generation persisted' }
