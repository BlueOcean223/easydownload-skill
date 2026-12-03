# Changelog

All notable changes to `easydownload-skill` (`easydl`) will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.1] - 2026-12-03

### Added
- **Bilibili 未登录 1080P**：未携带 `SESSDATA` 时在 `x/player/playurl` 请求中条件附带 `try_look=1`（登录态自动省略），使匿名用户可获取 1080P 流。
- **Bilibili 可读清晰度别名**：`--quality` 支持 `1080p`、`1080p+`、`1080p60`、`4k`、`720p`、`480p` 等人类可读写法与数字 ID（如 `80`、`112`、`120`），并区分 `1080P 高清 (80)` 与 `1080P 高码率 (112)`。
- **Bilibili 风控自恢复与错误分类**：遇到 HTTP 412 或业务码 `-412` / `-352` 且未携带 `buvid3` 时，会话内懒请求一次 `x/frontend/finger/spi` 缓存匿名 `buvid3`/`buvid4` 并重试一次；持续风控返回结构化错误码 `platform.risk_control`。
- **高画质缺档提示**：`InspectDocument` 新增可选字段 `warnings`（向后兼容 v2 契约），当 B 站存在高于当前可用流但当前会话无权获取的清晰度时给出明确提示。

### Fixed
- **修复 `--cookies` 静默失效**：移除静默吞错逻辑；对缺失、无法读取或解析失败的 Cookie 文件快速失败并返回结构化错误码；当传入内联原始 Cookie 字符串（如 `buvid3=xxx`）时返回 `cli.invalid_arguments` 并提示改用 Netscape `cookies.txt` 文件（不回显敏感值）。
- 更新 CLI 帮助文案、`README.md` 与 `SKILL.md` 说明 `--cookies` 接收文件路径。

## [0.2.0] - 2026-11-20

### Added
- 全新 Rust 单二进制实现（`easydl`），支持 macOS、Linux（静态 musl）与 Windows 五目标发布。
- 统一 `inspect` / `plan` / `execute` / `auth` 四动词命令与冻结的 v2 JSON / NDJSON 契约。
- 支持快手、小红书、抖音、B 站（含短链、番剧、合集/系列/播单、课堂、工坊与字幕）解析与下载，以及 Range 续传、并发分片、原子落盘与私密凭据存储。
- 平台抗脆弱优化：小红书 `originVideoKey` 无水印视频与原图探测、词法级状态解析与魔数扩展名识别；抖音 `ttwid` 自动注册重试与括号配对解析；B 站 CDN 节点优先级排序、Dolby/FLAC 音轨回退、DRM 检测与 FFmpeg `+faststart` 混流。

### Removed
- 移除旧版 TypeScript / Bun 实现。

## [0.1.0] - 2026-07-16

### Added
- 首个基于 Bun 的多平台媒体下载 CLI 与技能发布，支持小红书、抖音与 B 站基础解析下载。

[Unreleased]: https://github.com/BlueOcean223/easydownload-skill/compare/v0.2.1...HEAD
[0.2.1]: https://github.com/BlueOcean223/easydownload-skill/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/BlueOcean223/easydownload-skill/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/BlueOcean223/easydownload-skill/releases/tag/v0.1.0
