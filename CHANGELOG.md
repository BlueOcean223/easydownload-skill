# Changelog

All notable changes to `easydownload-skill` (`easydl`) will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.3] - 2026-12-05

### Changed
- **暂时停用依赖 `douyin-open-cli` 的抖音评论区原图与授权 CLI 参数（代码保留待观察）**：
  - 由于抖音官方 `douyin-open-cli` 在 `v1.0.12` 版本中移除了 `comment list`、`comment reply-list`、`video get`、`user profile` 等核心命令并大幅收紧默认授权范围，CLI 层暂时不再对外提供全局 `--douyin-cli`、`inspect/plan/download` 评论参数（`--comments`、`--comment-mode`、`--author-only`、`--max-comment-pages`、`--max-reply-threads`）、`execute --douyin-auth`、`--config-key douyin-cli` 及 `--no-dedupe`（通用 `--dedupe` 保留）。
  - 底层 `src/douyin_cli.rs`、`DouyinResolver::resolve_comments`、`runtime_config` 既有字段兼容及 CLI 辅助实现均暂予保留并补充中文注释，待官方后续恢复后再行评估重新开放。
  - 抖音普通视频与图集解析下载不受影响；同步更新 `README.md`、`SKILL.md` 与 CLI 回归测试。
- **CI 与发布工作流改进**：在 `.gitattributes` 中固定 `tests/fixtures/` 为 LF 行尾以修复 Windows 契约校验，并在 GitHub Release 自动附加对应版本的 `CHANGELOG.md` 发布说明。

## [0.2.2] - 2026-12-04

### Added
- **抖音评论区与楼中楼无水印原图抓取（基于 `douyin-open-cli`）**：
  - `inspect` / `plan` / `download` 新增 `--comments` 及其筛选参数（`--comment-mode top|smart|all`、`--author-only`、`--max-comment-pages`、`--max-reply-threads`），支持 5 并发扫描楼中楼回复、优先取 `origin_url` 无水印原图并自动忽略 `sticker` 表情包与带水印链接。
  - 复用既有 `execute` 动词新增 `--douyin-auth create|poll|wait|status|logout` 扫码登录管理，以及全局 `--douyin-cli`、`EASYDL_DOUYIN_CLI` 与 `execute --config set --config-key douyin-cli` 路径配置。
  - 下载执行器新增 `--dedupe` / `--no-dedupe` 内容级 SHA-256 去重（ZIP 归档与目录多文件模式均生效，`download --comments` 默认开启），自动跳过作者重复回复上传的字节相同原图。
  - `douyin-open-cli` 调用增加对瞬时网关 HTTP 5xx / 超时的自动重试，并补全集成测试与 `SKILL.md` / `README.md` 文档。

### Security
- **配置目录与私有文件存储加固**：未设置 `EASYDL_CONFIG_DIR` / `XDG_CONFIG_HOME` / `HOME`（及 Windows `APPDATA` / `LOCALAPPDATA` / `USERPROFILE`）时显式 fail-closed，不再回退写入当前工作目录；私有文件与配置目录读写拒绝符号链接与非普通文件、使用 OS 随机临时文件名 + `fchmod 0600` + 进程/文件双锁原子替换，且 `auth.json` / 扫码轮询解析失败不再回显原始凭据内容。
- **凭据作用域与跳转/SSRF 防护**：所有 HTTP 客户端统一校验代理 scheme 与主机；显式重定向仅遵循 `301/302/303/307/308`、禁止 HTTPS→HTTP 降级、阻止非回环来源跳转至回环/私网/链路本地地址、跨源自动剥离敏感与自定义请求头；`CredentialStore` 严格校验 B 站 HTTPS origin allowlist，且显式传入 `--cookies` 时永不回退读取本地 `auth.json`。
- **FFmpeg 与外部 CLI 安全**：FFmpeg 混流强制启用 `-protocol_whitelist file`、`-format_whitelist` 白名单与 600s 执行超时，失败或超时自动清理 `.part` 文件；`douyin-open-cli` 调用严格校验数字 ID 与分页游标、对非幂等登录/登出操作禁用自动重试、16 MiB stdout 硬上限、超时即刻 `kill` 并在诊断输出中脱敏凭据。
- **平台解析 SSRF 与路径隔离**：快手 URL 提取与短链重定向强制主机 allowlist 并为 API 响应加上限；小红书原图/原画 token 严格校验段字符与 `origin` 一致性且 `HEAD` 探测禁用重定向；B 站与多平台路由优先匹配显式 URL 再匹配锚定裸 ID，防止分享文本中的 `[EP01]` 劫持路由。
- **CI/发布流加固**：`rust-release.yml` 改为最小权限（仅 `bundle` job 授予 `contents: write`）、禁用并发取消、收紧 semver tag 正则；`rust.yml` 新增 macOS / Windows 测试矩阵；`smoke-real.sh` 补齐 `--` 参数分隔与 `EASYDL_BIN` 校验。

### Fixed
- **修复 `--bilibili-auth wait` 参数冲突**：移除重复校验块，使 `--auth-interval-ms` 与 `--auth-timeout-seconds` 可正常配合 `wait` 使用，同时修复 `Set-Cookie` 含逗号值截断、零间隔忙等与过期二维码残余 PNG 清理。
- **下载器断点续传、分片与原子落盘**：限制 `--chunk-size >= 4 KiB`、分片数 `<= 10,000` 与全局 64 并发 HTTP 传输；分片下载 fail-fast 并以原子计数器上报进度（无锁外发事件）；响应流增加实时超读上限；`--overwrite` 不再在下载前删除旧文件，`Skip`/`Rename` 在 Unix 上采用非覆盖 `hard_link` 发布并加并发目标预留；`--dedupe` 预哈希既有文件并在发布失败时回滚；`probe_source` 瞬时失败不再误删已有 `.part`，支持刷新签名 CDN URL 后的逻辑续传与 partial ZIP 状态精确识别。
- **平台适配细节修复**：B 站字幕改为在 `create_plan` 时按选中分P懒加载（消除合集/多P N+1 请求）、多P文件名保留 `P01` 序号并消歧重名语言、解析 DASH `deadline` 过期时间；抖音评论区原图文件名改为基于 `cid` + `uri` 哈希的稳定命名（避免点赞变化破坏续传）、`play_addr` 兜底走无水印选择并保留多条备用视频源；快手合并 `mainMvUrls` 镜像并保留图集/音乐多 CDN 回退；统一跨平台文件主名 UTF-8 字节截断与 Windows 保留名转义。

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

[Unreleased]: https://github.com/BlueOcean223/easydownload-skill/compare/v0.2.3...HEAD
[0.2.3]: https://github.com/BlueOcean223/easydownload-skill/compare/v0.2.2...v0.2.3
[0.2.2]: https://github.com/BlueOcean223/easydownload-skill/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/BlueOcean223/easydownload-skill/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/BlueOcean223/easydownload-skill/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/BlueOcean223/easydownload-skill/releases/tag/v0.1.0
