**[下载最新版（Windows x64）](https://github.com/OYcedar/WhisperJAV-Auto/releases/latest)** · **[直接下载 v2.1.0 完整包 ZIP](https://github.com/OYcedar/WhisperJAV-Auto/releases/download/v2.1.0/WhisperJAV-Auto-v2.1.0-windows-x64.zip)** · [单独下载最新版 EXE](https://github.com/OYcedar/WhisperJAV-Auto/releases/latest/download/whisperjav-auto.exe) · [SHA-256 校验文件](https://github.com/OYcedar/WhisperJAV-Auto/releases/latest/download/SHA256SUMS.txt)

# WhisperJAV-Auto

批量为本地或 NAS 上的日语视频生成中文字幕。程序用 WhisperJAV 在本机做双遍语音识别，再用 DeepSeek 翻译，最后把 `示例.srt` 保存到 `示例.mp4` 旁边。已有字幕会保留。

**首次安装请下载完整 ZIP**，里面有编译好的程序、中文启动入口和配置模板，无需安装 Rust。GitHub 自动生成的 `Source code` 压缩包只含源码。

> 正式翻译会将字幕文本发送给 DeepSeek，可能产生 API 费用。可以先预览待处理列表，预览不会调用翻译服务。

## 1. 安装引擎和自动处理工具

1. 从 [WhisperJAV 1.10.4 官方发布页](https://github.com/meizhong986/WhisperJAV/releases/tag/v1.10.4) 下载 `WhisperJAV-1.10.4-Windows-x86_64.exe`，按向导安装并记下安装目录。官方 Windows 安装包自带 Python 和 FFmpeg。已装好引擎和翻译组件的用户可以跳过这一步。详见 [WhisperJAV 中文文档](https://meizhong986.github.io/WhisperJAV/zh/)。
2. 把上方的 **WhisperJAV-Auto 完整 ZIP** 解压到另一个可写目录，例如 `D:\WhisperJAV-Auto`。打开后应能看到三个中文 BAT 文件、`config.example.json` 和 `bin\whisperjav-auto.exe`。保留这个目录结构。
3. 打开 [DeepSeek 的 API 密钥页面](https://platform.deepseek.com/api_keys)，准备好自己的密钥。在 Windows 开始菜单搜索“编辑帐户的环境变量”，在“用户变量”中新建 `DEEPSEEK_API_KEY`，值填入密钥。保存后重新打开终端或启动程序。

## 2. 先用一个视频试跑

在解压目录新建 `待处理视频` 文件夹，放入一个已下载完成、没有字幕的视频。复制一份 [config.example.json](./config.example.json)，将副本命名为 `config.json`，与三个 BAT 放在一起。请在资源管理器中显示文件扩展名，避免误存为 `config.json.txt`。

首次试跑可以直接把下面的完整内容保存到 `config.json`。已有配置的用户只需修改相应字段。未填写的选项会使用程序内置的默认值。

```json
{
  "paths": {
    "videoRoots": ["待处理视频"],
    "whisperJavInstallDir": "%LOCALAPPDATA%\\WhisperJAV"
  },
  "processing": {
    "maxFilesPerRun": 1,
    "minAgeMinutes": 0
  }
}
```

- **引擎位置**　如果安装时选了其他目录，将 `whisperJavInstallDir` 改为实际安装根目录，例如 `"D:\\WhisperJAV-1.10.4"`。目录下应能找到 `Scripts\whisperjav.exe` 或 `.venv\Scripts\whisperjav.exe`，同目录还需有 `whisperjav-translate.exe`。
- **视频位置**　示例中的相对路径指向解压目录下的 `待处理视频`。批量处理时可改为 `["D:\\视频", "X:\\电影"]`。程序会扫描子目录。JSON 中的反斜杠要写成 `\\`。
- **数量和等待时间**　试跑时每轮最多处理 1 个视频，不设等待时间。批量处理时，建议将 `maxFilesPerRun` 改为 `0`（不限数量），将 `minAgeMinutes` 改回 `30`，让程序跳过最近 30 分钟内仍有改动的文件。

## 3. 预览并生成字幕

想先确认会处理哪些视频，可以在解压目录的地址栏输入 `pwsh` 并按回车，打开 [PowerShell 7](https://learn.microsoft.com/zh-cn/powershell/scripting/install/install-powershell-on-windows) 后粘贴以下命令。也可以跳过预览，直接使用下方的 BAT 入口。

```powershell
if ($PSVersionTable.PSEdition -ne 'Core' -or $PSVersionTable.PSVersion.Major -lt 7) { throw '请使用 PowerShell 7' }
.\bin\whisperjav-auto.exe check
if ($LASTEXITCODE -ne 0) { throw '请先修正上方提示的配置问题' }
.\bin\whisperjav-auto.exe scan --list
if ($LASTEXITCODE -ne 0) { throw '请检查视频目录或 MKV 探测错误' }
```

预览时应看到“配置检查通过”和预期的视频路径。准备好后，双击 **开启中文字幕自动处理.bat**。首次使用时可能需要联网下载默认的 `large-v2` 模型，请保持窗口打开，等待转录和翻译完成。

例如，试跑 `待处理视频\示例.mp4` 成功后，同一文件夹里会出现 `示例.srt`。再次运行时，程序会跳过这个已有字幕的视频。

| 双击文件 | 作用 |
| --- | --- |
| `开启中文字幕自动处理.bat` | 打开开关并立即处理一轮，在当前窗口显示进度 |
| `查看中文字幕处理状态.bat` | 查看引擎版本、当前任务、失败记录和日志位置 |
| `关闭中文字幕自动处理.bat` | 关闭开关，并通知本轮转录和翻译退出 |

**每次开启只跑一轮。** 显示 `ON` 且“当前空闲”时，新增视频后可以再次双击开启。程序不会创建计划任务。已有计划任务可调用 `bin\whisperjav-auto.exe run`，开关关闭时会自动跳过。

## 中断后怎么继续

1. 如需中途停下，按 `Ctrl+C` 或双击 **关闭中文字幕自动处理.bat**。等待退出，保留原视频、`config.json` 和工作目录。意外关窗后也可以恢复已保存的进度。
2. 重新双击 **开启中文字幕自动处理.bat**。程序会自动接管无人占用的空锁。切勿手动删除正在使用的锁。
3. 如果有完整本地副本，程序会先校验，匹配后跳过复制。开始转录后会重新加载模型、切分音频，逐段核对断点。看日志里的“已复用”和“新识别”即可确认实际进度。

v2.1.0 支持在 WhisperJAV 1.10.4 的 Fidelity、Balanced 两遍中分别恢复进度。升级自 v2.0.0 时，还会检查原工作目录中的 Fidelity 分段记录。缺少完整记录、音频不符或中断时尚未写完的片段会重新识别。更换视频、模型或处理参数可能会建立新任务。

## 常见问题

| 遇到的情况 | 怎么处理 |
| --- | --- |
| 找不到引擎或 FFprobe | 检查 `whisperJavInstallDir` 是否指向引擎根目录。确认翻译组件已安装，且 FFmpeg 和 FFprobe 在安装目录内或系统 `PATH` 中。 |
| 找不到密钥 | 检查用户变量名是否为 `DEEPSEEK_API_KEY`，并重新打开终端。`check` 只确认已配置密钥，不验证有效性或余额。 |
| 扫描到视频，但本轮为 0 | 查看扫描统计。程序默认跳过最近 30 分钟内修改的视频、已有外挂字幕或 MKV 内嵌字幕的视频，以及带 `-C` 等标记的文件。 |
| 显示“视频锁正在使用或无法安全接管” | 检查本机和其他访问 NAS 的电脑是否仍在处理同一视频。等待占用解除后再开。非空锁或指向其他文件的链接会保留。 |
| 翻译中断或写回失败 | 修复网络、余额或写入权限后重新开启。保留 `work` 可复用已完成的转录或译文。写回失败时也请检查 `manual-output`。 |

更多选项见 [详细使用说明](./使用说明.md)，包括 NAS 映射、模型缓存、并发数、跳过规则和日志位置。请勿公开 `config.json`、密钥、日志、工作目录或字幕。

## 更新版本

先停止当前任务，备份 `config.json` 和未完成任务的工作目录。已在使用 Rust 版且只需更新程序时，可下载单独的 EXE，替换 `bin\whisperjav-auto.exe`。从旧 PowerShell 版迁移或需要更新启动入口时，请下载完整 ZIP，保留原配置并重新检查引擎路径。

<details>
<summary>开发者选读 · 从源码编译和运行测试</summary>

安装稳定版 Rust、Cargo 和 Windows C++ 构建工具，在仓库根目录打开 PowerShell 7。以下命令将程序安装到 `bin`，仅在配置文件不存在时复制模板。重新编译并替换已安装的程序时，可以在安装命令末尾添加 `--force`。

```powershell
if ($PSVersionTable.PSEdition -ne 'Core' -or $PSVersionTable.PSVersion.Major -lt 7) { throw '请使用 PowerShell 7' }
cargo install --path . --root . --locked --no-track
if ($LASTEXITCODE -ne 0) { throw '编译安装失败' }
if (!(Test-Path -LiteralPath '.\config.json')) {
    Copy-Item -LiteralPath '.\config.example.json' -Destination '.\config.json'
}
```

以下检查需要安装 rustfmt 和 Clippy。集成测试使用临时样本和模拟工具，无需真实视频、模型或 API 密钥。

```powershell
if ($PSVersionTable.PSEdition -ne 'Core' -or $PSVersionTable.PSVersion.Major -lt 7) { throw '请使用 PowerShell 7' }
cargo fmt --all -- --check
if ($LASTEXITCODE -ne 0) { throw '格式检查失败' }
cargo clippy --locked --all-targets -- -D warnings
if ($LASTEXITCODE -ne 0) { throw 'Clippy 检查失败' }
cargo test --locked
if ($LASTEXITCODE -ne 0) { throw '测试失败' }
```

分段适配测试需要使用装有 `srt` 的 WhisperJAV 环境，在仓库根目录用该环境的 Python 运行 `python -I -B tests/test_scene_resume.py`。测试不加载模型。

</details>
