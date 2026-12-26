if ($PSVersionTable.PSEdition -ne 'Core' -or $PSVersionTable.PSVersion.Major -lt 7) { throw 'PowerShell 7 required' }
$ErrorActionPreference = 'Stop'
$base = Split-Path -Parent $PSScriptRoot
$exe = Join-Path $base 'bin\whisperjav-auto.exe'
if (!(Test-Path -LiteralPath $exe -PathType Leaf)) { throw '缺少 Rust 程序，请按使用说明编译安装。' }
& $exe --config (Join-Path $base 'config.json') status
exit $LASTEXITCODE
