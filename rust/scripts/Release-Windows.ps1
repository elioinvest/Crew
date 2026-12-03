[CmdletBinding()]
param(
    [string]$ExistingArchive,
    [switch]$Install
)

$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') { throw 'This script packages the Windows build of Crew.' }

$rustRoot = Split-Path -Parent $PSScriptRoot
$repoRoot = Split-Path -Parent $rustRoot
$manifest = Get-Content -LiteralPath (Join-Path $rustRoot 'Cargo.toml') -Raw
$versionMatch = [regex]::Match($manifest, '(?m)^version\s*=\s*"(?<version>[0-9]+\.[0-9]+\.[0-9]+)"\s*$')
if (!$versionMatch.Success) { throw 'Could not read the Crew workspace version.' }
$version = $versionMatch.Groups['version'].Value
$releaseDir = Join-Path $repoRoot "release\v$version"
$buildDir = Join-Path $rustRoot 'target\release'
$conptyDir = Join-Path $rustRoot 'vendor\conpty'
$sources = [ordered]@{
    'crew.exe' = Join-Path $buildDir 'crew.exe'
    'crew-cli.exe' = Join-Path $buildDir 'crew-cli.exe'
    'conpty.dll' = Join-Path $conptyDir 'conpty.dll'
    'OpenConsole.exe' = Join-Path $conptyDir 'OpenConsole.exe'
    'ConPTY-LICENSE.md' = Join-Path $conptyDir 'README.md'
}
$files = @($sources.Keys)
Add-Type -AssemblyName System.IO.Compression.FileSystem

if ($ExistingArchive) {
    $archivePath = (Get-Item -LiteralPath $ExistingArchive).FullName
} else {
    $archivePath = Join-Path $releaseDir "Crew-Rust-$version-win-x64.zip"
    foreach ($name in $files) {
        if (!(Test-Path -LiteralPath $sources[$name] -PathType Leaf)) {
            throw "Build crew-app and crew-cli in release mode and check the vendored ConPTY files. Missing $($sources[$name])."
        }
    }
    if ((Get-Item -LiteralPath $sources['crew.exe']).VersionInfo.FileVersion -ne $version) {
        throw "Build the current workspace version ($version) before packaging it."
    }
    if (Test-Path -LiteralPath $archivePath) {
        throw "The release archive already exists. Use -ExistingArchive to install it: $archivePath"
    }
    New-Item -ItemType Directory -Path $releaseDir -Force | Out-Null
    $stagedArchive = Join-Path $releaseDir ('.crew-' + [Guid]::NewGuid().ToString('N') + '.zip')
    try {
        $archive = [IO.Compression.ZipFile]::Open($stagedArchive, [IO.Compression.ZipArchiveMode]::Create)
        try {
            foreach ($name in $files) {
                [IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                    $archive, $sources[$name], $name, [IO.Compression.CompressionLevel]::Optimal
                ) | Out-Null
            }
        } finally {
            $archive.Dispose()
        }
        Move-Item -LiteralPath $stagedArchive -Destination $archivePath
    } finally {
        if (Test-Path -LiteralPath $stagedArchive) { Remove-Item -LiteralPath $stagedArchive }
    }
}

"Release archive: $archivePath"
if (!$Install) { return }

$installRoot = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'Programs\Crew'
$installDir = Join-Path $installRoot $version
$exe = Join-Path $installDir 'crew.exe'
$archive = [IO.Compression.ZipFile]::OpenRead($archivePath)
$stagedInstall = $null
try {
    $entries = @($archive.Entries)
    if ($entries.Count -ne $files.Count -or (Compare-Object $files @($entries.FullName) -CaseSensitive)) {
        throw 'The Crew release must contain the two Crew executables and the three ConPTY files at its root.'
    }
    $candidate = $installDir
    if (!(Test-Path -LiteralPath $installDir)) {
        New-Item -ItemType Directory -Path $installRoot -Force | Out-Null
        $stagedInstall = Join-Path $installRoot ('.crew-' + [Guid]::NewGuid().ToString('N'))
        Expand-Archive -LiteralPath $archivePath -DestinationPath $stagedInstall
        $candidate = $stagedInstall
    }
    foreach ($name in $files) {
        $inputStream = $archive.GetEntry($name).Open()
        try { $hash = (Get-FileHash -InputStream $inputStream).Hash }
        finally { $inputStream.Dispose() }
        if ($hash -ne (Get-FileHash -LiteralPath (Join-Path $candidate $name)).Hash) {
            throw "The installation differs from the archive: $name. Existing files were left in place."
        }
    }
    if ((Get-Item -LiteralPath (Join-Path $candidate 'crew.exe')).VersionInfo.FileVersion -ne $version) {
        throw "The archive does not match the workspace version ($version). No shortcuts were updated."
    }
    if ($stagedInstall) {
        $verifiedRoot = (Get-Item -LiteralPath $installRoot).FullName
        $verifiedStage = (Get-Item -LiteralPath $stagedInstall).FullName
        $verifiedDestination = [IO.Path]::GetFullPath($installDir)
        if ((Split-Path -Parent $verifiedStage) -ne $verifiedRoot -or
            (Split-Path -Parent $verifiedDestination) -ne $verifiedRoot) {
            throw 'The staged installation and destination must be directly inside the Crew installation root.'
        }
        [IO.Directory]::Move($verifiedStage, $verifiedDestination)
    }
} finally {
    $archive.Dispose()
    if ($stagedInstall -and (Test-Path -LiteralPath $stagedInstall)) {
        foreach ($name in $files) {
            $partialFile = Join-Path $stagedInstall $name
            if (Test-Path -LiteralPath $partialFile) { Remove-Item -LiteralPath $partialFile }
        }
        [IO.Directory]::Delete($stagedInstall)
    }
}
$shortcutDir = Split-Path -Parent $archivePath
$desktopLink = Join-Path ([Environment]::GetFolderPath('DesktopDirectory')) 'crew.exe.lnk'
$releaseLink = Join-Path $shortcutDir "Crew $version.lnk"
$shell = New-Object -ComObject WScript.Shell
if (Test-Path -LiteralPath $desktopLink) {
    $previous = $shell.CreateShortcut($desktopLink).TargetPath
    $knownInstall = $previous.StartsWith("$installRoot\", [StringComparison]::OrdinalIgnoreCase)
    $knownRelease = $previous.StartsWith("$repoRoot\release\", [StringComparison]::OrdinalIgnoreCase)
    if (!$knownInstall -and !$knownRelease) {
        throw "The existing desktop shortcut points outside known Crew locations: $previous"
    }
    if ($previous -ne $exe) {
        $backup = Join-Path $installDir 'Previous Crew shortcut.lnk'
        if (!(Test-Path -LiteralPath $backup)) { Copy-Item -LiteralPath $desktopLink -Destination $backup }
    }
}
foreach ($link in @($desktopLink, $releaseLink)) {
    $shortcut = $shell.CreateShortcut($link)
    $shortcut.TargetPath = $exe
    $shortcut.WorkingDirectory = $installDir
    $shortcut.Arguments = ''
    $shortcut.IconLocation = "$exe,0"
    $shortcut.Save()
    if ($shell.CreateShortcut($link).TargetPath -ne $exe) { throw "Could not verify shortcut: $link" }
    "Shortcut: $link"
}
"Installed Crew $version at $exe"
