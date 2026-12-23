# Собирает в dist установщик и latest.json для автообновления. Пути этого компьютера в программу не попадают.
$ErrorActionPreference = 'Stop'
$flags = '-C', 'target-feature=+crt-static',
    "--remap-path-prefix=$env:USERPROFILE=~",
    "--remap-path-prefix=$PSScriptRoot=."
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f

# Загрузчик для сервера: та же программа под Linux, собранная через zig. Её кладёт внутрь build.rs.
$linux = 'x86_64-unknown-linux-musl'
$tools = "$PSScriptRoot/target/tools"
$loader = "$PSScriptRoot/target/loader.gz"
if (-not (Test-Path "$tools/Scripts/cargo-zigbuild.exe")) {
    python -m venv $tools
    if ($LASTEXITCODE) { throw 'нужен Python 3' }
    & "$tools/Scripts/python" -m pip -q install 'ziglang==0.17.1' 'cargo-zigbuild==0.25.0'
    if ($LASTEXITCODE) { throw 'не установить zig' }
}
rustup target add $linux
if ($LASTEXITCODE) { throw "нет поддержки $linux" }
$env:CARGO_ZIGBUILD_ZIG_PATH = "$tools/Lib/site-packages/ziglang/zig.exe"
$env:TORRENTSPEEDY_LOADER = $null
& "$tools/Scripts/cargo-zigbuild" zigbuild --manifest-path "$PSScriptRoot/Cargo.toml" --profile loader --target $linux --bin torrentspeedy-cli
if ($LASTEXITCODE) { throw 'загрузчик для сервера не собрался' }
$source = [IO.File]::OpenRead("$PSScriptRoot/target/$linux/loader/torrentspeedy-cli")
$packed = [IO.Compression.GZipStream]::new([IO.File]::Create($loader), [IO.Compression.CompressionLevel]::SmallestSize)
$source.CopyTo($packed)
$packed.Dispose()
$source.Dispose()
$env:TORRENTSPEEDY_LOADER = $loader

# Без ключа владельца установщик соберётся, но обновить им установленные программы нельзя.
$key = "$env:USERPROFILE/.tauri/torrentspeedy-updater.key"
$signed = Test-Path $key
$options = @()
if ($signed) {
    $env:TAURI_SIGNING_PRIVATE_KEY = $key
    $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = ''
} else {
    Write-Warning "нет ключа $key, файлов для автообновления не будет"
    $options = '--config', '{"bundle":{"createUpdaterArtifacts":false}}'
}

Push-Location "$PSScriptRoot/app"
try {
    npx --yes '@tauri-apps/cli@2.13.1' build @options
    if ($LASTEXITCODE) { throw 'сборка не удалась' }
} finally {
    Pop-Location
    $env:TAURI_SIGNING_PRIVATE_KEY = $env:TORRENTSPEEDY_LOADER = $null
}

$version = (Select-String "$PSScriptRoot/Cargo.toml" -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
$setup = "$PSScriptRoot/target/release/bundle/nsis/TorrentSpeedy_${version}_x64-setup.exe"
$dist = "$PSScriptRoot/dist"
New-Item -ItemType Directory -Force $dist | Out-Null
Remove-Item "$dist/latest.json" -ErrorAction Ignore
Copy-Item $setup "$dist/TorrentSpeedy-setup.exe"
if ($signed) {
    @{
        version = $version
        pub_date = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
        platforms = @{
            'windows-x86_64' = @{
                url = "https://github.com/StreetYo/TorrentSpeedy/releases/download/v$version/TorrentSpeedy-setup.exe"
                signature = (Get-Content "$setup.sig" -Raw).Trim()
            }
        }
    } | ConvertTo-Json -Depth 5 | Set-Content "$dist/latest.json"
}
