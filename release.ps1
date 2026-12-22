# Собирает установщик в dist. Пути этого компьютера в программу не попадают.
$ErrorActionPreference = 'Stop'
$flags = '-C', 'target-feature=+crt-static',
    "--remap-path-prefix=$env:USERPROFILE=~",
    "--remap-path-prefix=$PSScriptRoot=."
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f

Push-Location "$PSScriptRoot/app"
try {
    npx --yes '@tauri-apps/cli@2.13.1' build
    if ($LASTEXITCODE) { throw 'сборка не удалась' }
} finally { Pop-Location }

$version = (Select-String "$PSScriptRoot/Cargo.toml" -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
New-Item -ItemType Directory -Force "$PSScriptRoot/dist" | Out-Null
Copy-Item "$PSScriptRoot/target/release/bundle/nsis/TorrentSpeedy_${version}_x64-setup.exe" "$PSScriptRoot/dist/TorrentSpeedy-setup.exe"
