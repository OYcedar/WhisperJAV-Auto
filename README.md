# WhisperJAV-Auto

A Windows Rust application for generating same-name Chinese SRT files. It scans local folders or a NAS, runs two serial [WhisperJAV](https://github.com/meizhong986/WhisperJAV) passes, translates via the WhisperJAV DeepSeek client, checks the cue timings, and publishes without overwriting an existing subtitle.

[中文使用说明](./使用说明.md) covers daily use, configuration, recovery and troubleshooting.

## Quick start

1. Install [WhisperJAV 1.10.4](https://github.com/meizhong986/WhisperJAV/releases/tag/v1.10.4) with its translation dependencies. Make FFmpeg and FFprobe available in the installation or on PATH.
2. Build from the project directory with stable Rust, Cargo and the Windows C++ build tools. This also creates a private configuration on first setup. Existing configurations are preserved.

```powershell
if ($PSVersionTable.PSEdition -ne 'Core' -or $PSVersionTable.PSVersion.Major -lt 7) { throw 'PowerShell 7 required' }
cargo install --path . --root . --locked --no-track
if ($LASTEXITCODE -ne 0) { throw 'Build failed' }
if (!(Test-Path -LiteralPath '.\config.json')) {
    Copy-Item -LiteralPath '.\config.example.json' -Destination '.\config.json'
}
```

3. Edit `config.json`. Set your video roots, the WhisperJAV install directory, a local work directory and the model cache. Make `DEEPSEEK_API_KEY` available to the user running the program.
4. Check the installation and preview the queue from PowerShell 7. These checks do not call DeepSeek.

```powershell
if ($PSVersionTable.PSEdition -ne 'Core' -or $PSVersionTable.PSVersion.Major -lt 7) { throw 'PowerShell 7 required' }
.\bin\whisperjav-auto.exe check
if ($LASTEXITCODE -ne 0) { throw 'Check failed' }
.\bin\whisperjav-auto.exe scan --list
if ($LASTEXITCODE -ne 0) { throw 'Scan incomplete' }
```

5. Double-click `开启中文字幕自动处理.bat` to enable and run one round. Translation sends subtitle text to DeepSeek and may incur charges. Use `查看中文字幕处理状态.bat` to inspect progress and `关闭中文字幕自动处理.bat` to stop. The program does not install a schedule. An existing scheduler can invoke `bin\whisperjav-auto.exe run` to honor the enabled flag.

## Development

Run the following in the project directory. The integration suite supplies its own test tools and disposable media. It does not open your library or need an API key.

```powershell
if ($PSVersionTable.PSEdition -ne 'Core' -or $PSVersionTable.PSVersion.Major -lt 7) { throw 'PowerShell 7 required' }
cargo fmt --all -- --check
if ($LASTEXITCODE -ne 0) { throw 'Formatting check failed' }
cargo clippy --locked --all-targets -- -D warnings
if ($LASTEXITCODE -ne 0) { throw 'Clippy failed' }
cargo test --locked
if ($LASTEXITCODE -ne 0) { throw 'Tests failed' }
```

To replace an installed binary after a code change, stop any running round and append `--force` to the install command.

Keep `config.json`, runtime data, logs, local media, subtitles, backups and credentials private. The repository ignores local builds and standard runtime directories.
