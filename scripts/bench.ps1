#requires -Version 7.0
[CmdletBinding()]
param(
    [string]$Exe = 'target/release/newzip.exe',
    [int]$FileCount = 2000,
    [int]$DirectoryCount = 20,
    [int]$MaxDepth = 4,
    [int]$MaxFileBytes = 4096,
    [int]$Seed = 1337,
    [string]$SevenZipPath,
    [string]$BandizipPath,
    [string]$ScratchRoot = '.work/bench-scratch'
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Resolve-Executable {
    param([string]$Path, [string]$Label)

    if ([string]::IsNullOrWhiteSpace($Path)) {
        throw "$Label path is empty."
    }
    if (-not [IO.Path]::IsPathRooted($Path)) {
        $Path = Join-Path $script:RepoRoot $Path
    }
    $resolved = Resolve-Path -LiteralPath $Path -ErrorAction Stop
    if (-not (Test-Path -LiteralPath $resolved.ProviderPath -PathType Leaf)) {
        throw "$Label is not a file: $($resolved.ProviderPath)"
    }
    return $resolved.ProviderPath
}

function Find-Executable {
    param([string]$Name, [string]$ExplicitPath, [string]$Label)

    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        return (Resolve-Executable -Path $ExplicitPath -Label $Label)
    }
    $command = Get-Command -Name $Name -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if ($null -eq $command) {
        return $null
    }
    return (Resolve-Executable -Path $command.Source -Label $Label)
}

function Invoke-Native {
    param([string]$FilePath, [object[]]$Arguments)

    $startInfo = [Diagnostics.ProcessStartInfo]::new()
    $startInfo.FileName = $FilePath
    $startInfo.WorkingDirectory = $script:RepoRoot
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    foreach ($argument in $Arguments) {
        [void]$startInfo.ArgumentList.Add([string]$argument)
    }

    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $startInfo
    $stopwatch = [Diagnostics.Stopwatch]::new()
    try {
        $stopwatch.Start()
        [void]$process.Start()
        $stdoutTask = $process.StandardOutput.ReadToEndAsync()
        $stderrTask = $process.StandardError.ReadToEndAsync()
        $process.WaitForExit()
        $stopwatch.Stop()
        $stdout = $stdoutTask.GetAwaiter().GetResult()
        $stderr = $stderrTask.GetAwaiter().GetResult()
        $exitCode = $process.ExitCode
    }
    finally {
        $stopwatch.Stop()
        $process.Dispose()
    }

    return [pscustomobject]@{
        ExitCode  = $exitCode
        ElapsedMs = $stopwatch.Elapsed.TotalMilliseconds
        StdOut    = $stdout
        StdErr    = $stderr
    }
}

function Get-Sha256 {
    param([string]$Path)

    $sha = [Security.Cryptography.SHA256]::Create()
    $stream = [IO.File]::OpenRead($Path)
    try {
        $hash = $sha.ComputeHash($stream)
    }
    finally {
        $stream.Dispose()
        $sha.Dispose()
    }
    return [Convert]::ToHexString($hash)
}

function New-DeterministicTree {
    param([string]$Root)

    $invariant = [Globalization.CultureInfo]::InvariantCulture
    $rng = [Random]::new($Seed)
    [void][IO.Directory]::CreateDirectory($Root)

    $directoryPaths = [Collections.Generic.List[string]]::new()
    $expectedDirectories = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    for ($index = 0; $index -lt $DirectoryCount; $index++) {
        $depth = ($index % $MaxDepth) + 1
        $parts = [Collections.Generic.List[string]]::new()
        $parts.Add('d' + $index.ToString('D4', $invariant))
        for ($level = 2; $level -le $depth; $level++) {
            $child = (($index * 17) + $level) % 10000
            $parts.Add('d' + $child.ToString('D4', $invariant))
        }
        $relative = $parts -join '/'
        $directoryPaths.Add($relative)

        $segments = $relative.Split('/')
        for ($length = 1; $length -le $segments.Length; $length++) {
            [void]$expectedDirectories.Add(($segments[0..($length - 1)] -join '/'))
        }
    }

    foreach ($relative in $expectedDirectories) {
        $path = [IO.Path]::Combine($Root, $relative.Replace([char]'/', [char][IO.Path]::DirectorySeparatorChar))
        [void][IO.Directory]::CreateDirectory($path)
    }

    $expectedFiles = [Collections.Generic.Dictionary[string, string]]::new([StringComparer]::OrdinalIgnoreCase)
    for ($index = 0; $index -lt $FileCount; $index++) {
        $directory = if ($directoryPaths.Count -eq 0) { '' } else { $directoryPaths[$rng.Next($directoryPaths.Count)] }
        $name = 'f' + $index.ToString('D7', $invariant) + '.bin'
        $relative = if ($directory.Length -eq 0) { $name } else { "$directory/$name" }
        $path = [IO.Path]::Combine($Root, $relative.Replace([char]'/', [char][IO.Path]::DirectorySeparatorChar))

        $length = $rng.Next($MaxFileBytes + 1)
        $bytes = [byte[]]::new([int]$length)
        $rng.NextBytes($bytes)
        [IO.File]::WriteAllBytes($path, $bytes)
        $expectedFiles.Add($relative, (Get-Sha256 -Path $path))
    }

    return [pscustomobject]@{
        Root        = $Root
        Directories = $expectedDirectories
        Files       = $expectedFiles
    }
}

function Get-TreeSnapshot {
    param([string]$Root)

    $directories = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    $files = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    $queue = [Collections.Generic.Queue[string]]::new()
    $queue.Enqueue($Root)

    while ($queue.Count -gt 0) {
        $current = $queue.Dequeue()
        foreach ($entry in [IO.Directory]::EnumerateFileSystemEntries($current)) {
            $attributes = [IO.File]::GetAttributes($entry)
            if (($attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "Extracted tree contains a reparse point: $entry"
            }
            $relative = [IO.Path]::GetRelativePath($Root, $entry).Replace([char][IO.Path]::DirectorySeparatorChar, [char]'/')
            if (($attributes -band [IO.FileAttributes]::Directory) -ne 0) {
                [void]$directories.Add($relative)
                $queue.Enqueue($entry)
            }
            else {
                [void]$files.Add($relative)
            }
        }
    }

    return [pscustomobject]@{ Directories = $directories; Files = $files }
}

function Assert-Extraction {
    param([pscustomobject]$Manifest, [string]$Root)

    if (-not (Test-Path -LiteralPath $Root -PathType Container)) {
        throw "Extraction destination was not created: $Root"
    }
    $rootAttributes = [IO.File]::GetAttributes($Root)
    if (($rootAttributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "Extraction destination is a reparse point: $Root"
    }

    $actual = Get-TreeSnapshot -Root $Root
    if ($actual.Directories.Count -ne $Manifest.Directories.Count) {
        throw "Directory count mismatch: expected $($Manifest.Directories.Count), got $($actual.Directories.Count)."
    }
    if ($actual.Files.Count -ne $Manifest.Files.Count) {
        throw "File count mismatch: expected $($Manifest.Files.Count), got $($actual.Files.Count)."
    }
    foreach ($relative in $Manifest.Directories) {
        if (-not $actual.Directories.Contains($relative)) {
            throw "Missing extracted directory: $relative"
        }
    }
    foreach ($relative in $actual.Directories) {
        if (-not $Manifest.Directories.Contains($relative)) {
            throw "Unexpected extracted directory: $relative"
        }
    }
    foreach ($relative in $Manifest.Files.Keys) {
        if (-not $actual.Files.Contains($relative)) {
            throw "Missing extracted file: $relative"
        }
    }
    foreach ($relative in $actual.Files) {
        if (-not $Manifest.Files.ContainsKey($relative)) {
            throw "Unexpected extracted file: $relative"
        }
        $path = [IO.Path]::Combine($Root, $relative.Replace([char]'/', [char][IO.Path]::DirectorySeparatorChar))
        if ((Get-Sha256 -Path $path) -ne $Manifest.Files[$relative]) {
            throw "SHA256 mismatch: $relative"
        }
    }
}

function Invoke-Extraction {
    param([pscustomobject]$Tool, [string]$Archive, [pscustomobject]$Manifest, [string]$Scratch, [string]$RunName)

    $destination = Join-Path $Scratch "extract-$RunName-$($Tool.Name)"
    if (Test-Path -LiteralPath $destination) {
        throw "Extraction destination already exists: $destination"
    }

    try {
        if ($Tool.Kind -ne 'newzip') {
            New-Item -ItemType Directory -Path $destination -ErrorAction Stop | Out-Null
        }
        $arguments = switch ($Tool.Kind) {
            'newzip' { @('extract', $Archive, $destination, '--jobs', [string]$Tool.Jobs) }
            'tar'    { @('-xf', $Archive, '-C', $destination) }
            '7z'     { @('x', $Archive, ('-o' + $destination), '-y') }
            'bz'     { @('x', $Archive, ('-o:' + $destination), '-y') }
            default  { throw "Unsupported tool kind: $($Tool.Kind)" }
        }

        $result = Invoke-Native -FilePath $Tool.Path -Arguments $arguments
        if ($result.ExitCode -ne 0) {
            throw "$($Tool.Name) failed with exit code $($result.ExitCode).`nstdout:`n$($result.StdOut)`nstderr:`n$($result.StdErr)"
        }
        Assert-Extraction -Manifest $Manifest -Root $destination
        return $result
    }
    finally {
        $full = $null
        if (Test-Path -LiteralPath $destination) {
            $separators = [char[]]@([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)
            $removable = $false
            try {
                $full = [IO.Path]::GetFullPath((Resolve-Path -LiteralPath $destination -ErrorAction Stop).ProviderPath).TrimEnd($separators)
                $scratchFull = [IO.Path]::GetFullPath($Scratch).TrimEnd($separators)
                $parent = [IO.Path]::GetDirectoryName($full)
                $leaf = [IO.Path]::GetFileName($full)
                $removable = (
                    ($null -ne $parent) -and
                    ($leaf.Length -gt 8) -and
                    $leaf.StartsWith('extract-', [StringComparison]::OrdinalIgnoreCase) -and
                    [string]::Equals($parent, $scratchFull, [StringComparison]::OrdinalIgnoreCase)
                )
            }
            catch {
                $removable = $false
            }
            if ($removable) {
                if (([IO.File]::GetAttributes($full) -band [IO.FileAttributes]::ReparsePoint) -eq 0) {
                    Remove-Item -LiteralPath $full -Recurse -Force -ErrorAction Stop
                }
            }
        }
    }
}

function Remove-OwnedScratch {
    param([string]$Path, [string]$Base, [string]$RunId)

    $full = [IO.Path]::GetFullPath($Path)
    $prefix = [IO.Path]::GetFullPath($Base)
    $separator = [string][IO.Path]::DirectorySeparatorChar
    if (-not $prefix.EndsWith($separator, [StringComparison]::OrdinalIgnoreCase)) {
        $prefix += $separator
    }
    if (-not $full.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Refusing to clean a path outside the benchmark scratch root: $full"
    }
    if (-not (Test-Path -LiteralPath $full -PathType Container)) {
        return
    }
    if (([IO.File]::GetAttributes($full) -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "Refusing to clean a reparse point: $full"
    }
    $marker = Join-Path $full '.newzip-bench-owner'
    if (-not (Test-Path -LiteralPath $marker -PathType Leaf)) {
        throw "Refusing to clean an unguarded scratch folder: $full"
    }
    if ([IO.File]::ReadAllText($marker) -ne $RunId) {
        throw "Refusing to clean a scratch folder owned by another run: $full"
    }
    Remove-Item -LiteralPath $full -Recurse -Force -ErrorAction Stop
}

if (-not $IsWindows) {
    throw 'This benchmark requires Windows.'
}
if ($FileCount -lt 1) { throw 'FileCount must be at least 1.' }
if ($DirectoryCount -lt 0) { throw 'DirectoryCount cannot be negative.' }
if ($MaxDepth -lt 1 -or $MaxDepth -gt 32) { throw 'MaxDepth must be between 1 and 32.' }
if ($MaxFileBytes -lt 0 -or $MaxFileBytes -gt 67108864) { throw 'MaxFileBytes must be between 0 and 67108864.' }

$script:RepoRoot = [IO.Path]::GetFullPath((Split-Path -Parent $PSScriptRoot))
$newzipPath = Resolve-Executable -Path $Exe -Label 'NewZip executable'

$windowsTar = if ($env:SystemRoot) { Join-Path $env:SystemRoot 'System32\tar.exe' } else { $null }
$tarPath = if ($windowsTar -and (Test-Path -LiteralPath $windowsTar -PathType Leaf)) {
    Resolve-Executable -Path $windowsTar -Label 'Windows tar.exe'
}
else {
    Find-Executable -Name 'tar.exe' -ExplicitPath $null -Label 'Windows tar.exe'
}
if (-not $tarPath) { throw 'Windows tar.exe was not found.' }

$sevenZip = Find-Executable -Name '7z.exe' -ExplicitPath $SevenZipPath -Label '7-Zip'
$bandizip = Find-Executable -Name 'bz.exe' -ExplicitPath $BandizipPath -Label 'Bandizip'

$tools = [Collections.Generic.List[object]]::new()
$tools.Add([pscustomobject]@{ Name = 'newzip-jobs-1'; Kind = 'newzip'; Path = $newzipPath; Jobs = 1 })
$tools.Add([pscustomobject]@{ Name = 'newzip-jobs-4'; Kind = 'newzip'; Path = $newzipPath; Jobs = 4 })
$tools.Add([pscustomobject]@{ Name = 'windows-tar'; Kind = 'tar'; Path = $tarPath; Jobs = $null })
if ($sevenZip) { $tools.Add([pscustomobject]@{ Name = '7zip'; Kind = '7z'; Path = $sevenZip; Jobs = $null }) }
if ($bandizip) { $tools.Add([pscustomobject]@{ Name = 'bandizip'; Kind = 'bz'; Path = $bandizip; Jobs = $null }) }

$targetRoot = [IO.Path]::GetFullPath((Join-Path $script:RepoRoot 'target'))
New-Item -ItemType Directory -Path $targetRoot -Force -ErrorAction Stop | Out-Null
if (([IO.File]::GetAttributes($targetRoot) -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
    throw "Target directory is a reparse point: $targetRoot"
}
$scratchBase = if ([IO.Path]::IsPathRooted($ScratchRoot)) {
    [IO.Path]::GetFullPath($ScratchRoot)
}
else {
    [IO.Path]::GetFullPath((Join-Path $script:RepoRoot $ScratchRoot))
}
New-Item -ItemType Directory -Path $scratchBase -Force -ErrorAction Stop | Out-Null
if (([IO.File]::GetAttributes($scratchBase) -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
    throw "Scratch root is a reparse point: $scratchBase"
}

$runId = [Guid]::NewGuid().ToString('N')
$scratch = Join-Path $scratchBase "newzip-bench-$PID-$runId"
New-Item -ItemType Directory -Path $scratch -ErrorAction Stop | Out-Null
[IO.File]::WriteAllText((Join-Path $scratch '.newzip-bench-owner'), $runId)

try {
    $manifest = New-DeterministicTree -Root (Join-Path $scratch 'input')
    $archive = Join-Path $scratch 'fixture.zip'
    $createResult = Invoke-Native -FilePath $newzipPath -Arguments @('create', $archive, $manifest.Root)
    if ($createResult.ExitCode -ne 0) {
        throw "NewZip create failed with exit code $($createResult.ExitCode).`nstdout:`n$($createResult.StdOut)`nstderr:`n$($createResult.StdErr)"
    }
    if (-not (Test-Path -LiteralPath $archive -PathType Leaf) -or (Get-Item -LiteralPath $archive).Length -eq 0) {
        throw 'NewZip did not create a non-empty archive.'
    }

    Write-Host "Tree: files=$FileCount directories=$DirectoryCount maxDepth=$MaxDepth maxFileBytes=$MaxFileBytes seed=$Seed"
    Write-Host 'Warm-up and validation...'
    foreach ($tool in $tools) {
        [void](Invoke-Extraction -Tool $tool -Archive $archive -Manifest $manifest -Scratch $scratch -RunName "warmup-$($tool.Name)")
    }

    $timings = @{}
    foreach ($tool in $tools) {
        $timings[$tool.Name] = [Collections.Generic.List[double]]::new()
    }
    for ($trial = 0; $trial -lt 3; $trial++) {
        for ($offset = 0; $offset -lt $tools.Count; $offset++) {
            $tool = $tools[($offset + $trial) % $tools.Count]
            $result = Invoke-Extraction -Tool $tool -Archive $archive -Manifest $manifest -Scratch $scratch -RunName "trial-$trial-$($tool.Name)"
            $timings[$tool.Name].Add($result.ElapsedMs)
        }
    }

    $results = [Collections.Generic.List[object]]::new()
    foreach ($tool in $tools) {
        $values = @($timings[$tool.Name] | Sort-Object)
        if ($values.Count -ne 3) {
            throw "$($tool.Name) did not complete exactly three trials."
        }
        $results.Add([pscustomobject]@{
            Tool            = $tool.Name
            MedianElapsedMs = [Math]::Round($values[1], 3)
            Trials          = $values.Count
        })
    }
    $results | Format-Table -AutoSize
}
finally {
    Remove-OwnedScratch -Path $scratch -Base $scratchBase -RunId $runId
}
