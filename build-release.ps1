# Builds the release executable without embedding local folder paths.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$previous = $env:CARGO_ENCODED_RUSTFLAGS
$env:CARGO_ENCODED_RUSTFLAGS = @(
    "--remap-path-prefix=$env:USERPROFILE=home"
    "--remap-path-prefix=$cargoHome=cargo"
    "--remap-path-prefix=$PSScriptRoot=craft-updater"
) -join [char]0x1f
try {
    cargo build --release
    if ($LASTEXITCODE -ne 0) { throw 'The build failed.' }
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $previous
}

$exe = Join-Path $PSScriptRoot 'target\release\craft-updater.exe'
$text = [Text.Encoding]::Latin1.GetString([IO.File]::ReadAllBytes($exe))
foreach ($path in $env:USERPROFILE, $PSScriptRoot) {
    if ($text.Contains($path)) { Write-Warning "The executable still contains: $path" }
}
Write-Host "Done: $exe"
