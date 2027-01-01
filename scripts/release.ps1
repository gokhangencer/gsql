# Builds sqlnook.exe on this computer and publishes it as a GitHub release for the version in Cargo.toml.
#   scripts\release.ps1             build and check only
#   scripts\release.ps1 -Publish    also create the release; needs a signed-in GitHub CLI
param([switch]$Publish)

$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot)
$version = [regex]::Match((Get-Content Cargo.toml -Raw), '(?m)^version = "(.+?)"').Groups[1].Value
$tag = "v$version"

if ($Publish) {
    if (git status --porcelain) { throw 'Commit the changes first.' }
    git fetch --quiet origin
    if ((git rev-parse HEAD) -ne (git rev-parse '@{upstream}')) { throw 'Push the commits first.' }
}

# Compilers write source paths into the program, and with them the name of the user.
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { "$HOME\.cargo" }
$target = "$PWD\target\dist"
$env:RUSTFLAGS = "-C target-feature=+crt-static --remap-path-prefix=$cargoHome=cargo --remap-path-prefix=$PWD=sqlnook"
$env:_CL_ = "/d1trimfile:$cargoHome\ /d1trimfile:$PWD\"
$ErrorActionPreference = 'Continue'
& "$cargoHome\bin\cargo.exe" build --release --locked --target-dir $target
if ($LASTEXITCODE) { exit 1 }
$ErrorActionPreference = 'Stop'

$exe = "$target\release\sqlnook.exe"
$bytes = [IO.File]::ReadAllBytes($exe)
$user = Split-Path $HOME -Leaf
# As a path segment: a short name such as "GG" alone also matches machine code.
foreach ($encoding in [Text.Encoding]::GetEncoding(28591), [Text.Encoding]::Unicode) {
    foreach ($skip in 0, 1) {
        $text = $encoding.GetString($bytes, $skip, $bytes.Length - $skip)
        foreach ($segment in "\$user\", "/$user/") {
            if ($text.IndexOf($segment, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
                throw "The program contains the user name '$user'."
            }
        }
    }
}
$hash = (Get-FileHash $exe -Algorithm SHA256).Hash.ToLower()
# Cargo never deletes old test builds. Those of this program grow by gigabytes a day. The libraries stay until there are
# several copies of them; the next test build then takes some minutes longer.
$old = @('target\debug\build\sqlnook', 'target\debug\incremental')
$libraries = 'target\debug\build'
if ((Test-Path $libraries) -and (Get-ChildItem $libraries -Recurse -File | Measure-Object Length -Sum).Sum -gt 8GB) {
    $old += $libraries
}
foreach ($folder in $old) {
    if (Test-Path $folder) { Remove-Item $folder -Recurse -Force -ErrorAction Continue }
}

"$exe`n$tag, $([math]::Round($bytes.Length / 1MB)) MB, SHA-256 $hash"

if ($Publish) {
    $notes = "$target\notes.md"
    @(
        'Download `sqlnook.exe` and run it; there is nothing to install. It needs 64-bit Windows 10 version 1903 or later.'
        ''
        'The program is not signed, so Windows may warn at the first start: choose "More info" and "Run anyway".'
        'Oracle connections also need the Oracle Instant Client.'
        ''
        "SHA-256: ``$hash``"
    ) | Set-Content $notes -Encoding ascii
    gh release create $tag $exe THIRD_PARTY_LICENSES.txt --title "SqlNook $version" --notes-file $notes --target (git rev-parse HEAD)
    if ($LASTEXITCODE) { exit 1 }
}
