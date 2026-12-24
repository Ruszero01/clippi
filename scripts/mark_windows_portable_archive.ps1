$ErrorActionPreference = 'Stop'

$name = 'clippi-x86_64-pc-windows-msvc.zip'
$path = Join-Path $PWD "target/distrib/$name"
$manifestPath = Join-Path $PWD 'dist-manifest.json'
$manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json -AsHashtable
$artifact = $manifest.artifacts[$name]
if (-not $artifact.checksums.sha256 -or -not (Test-Path -LiteralPath "$path.sha256")) {
    throw "Missing cargo-dist checksum for $name"
}

$archive = [IO.Compression.ZipFile]::Open($path, [IO.Compression.ZipArchiveMode]::Update)
try {
    if (-not $archive.GetEntry('clippi.exe')) {
        throw "Missing clippi.exe in $name"
    }
    if (-not $archive.GetEntry('clippi.portable')) {
        [void]$archive.CreateEntry('clippi.portable')
    }
} finally {
    $archive.Dispose()
}

$hash = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
"$hash  $name" | Set-Content -LiteralPath "$path.sha256" -Encoding ascii
$artifact.checksums.sha256 = $hash
$manifest | ConvertTo-Json -Depth 100 | Set-Content -LiteralPath $manifestPath -Encoding utf8NoBOM
