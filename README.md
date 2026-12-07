# Miryn

**Miryn** 是一款全栈自研、零外部插件的跨平台远程桌面、免驱组网、内置 SSH/PTY 与双向文件快传平台，采用 **Rust Workspace + Tauri v2 + React 18** 架构，原生支持 **Windows 10/11、Linux（X11 / Wayland / Headless）与 Android 双向互控**。

---

## 核心特性

### 1. 高刷低延迟远程桌面（最高 4K @ 120 FPS）
- **三层内置编码链路**：Windows Media Foundation 硬件 H.264（NVENC / QSV / AMF）→ Windows 内置低延迟软件 H.264 MFT → SIMD JPEG 回落；客户端通过 Tauri `Channel` 零往返二进制推帧 + WebCodecs GPU `VideoDecoder` 硬解。
- **高刷精准节拍**：Windows DXGI Desktop Duplication 采集/编码双线程并行 + `timeBeginPeriod(1)` 1ms 高精度定时器 + GPU VSync 事件唤醒。
- **多显示器与超级屏**：自动识别并无缝切换 Windows/Linux 多显示器（精准坐标映射），支持虚拟分辨率超级屏、无线副屏、4:4:4 锐利文字模式、隐私黑屏、只读模式、画中画（PiP）小窗与可隐藏性能 HUD。

### 2. Android 双向互控手机版（ARM64-v8a）
- **手机控电脑**：原生 4 Tab 拇指流界面（`设备 / 快连 / 被控 / 我的`）、浅色/OLED 深色双配色、沉浸式全屏、触控板加速与惯性滑行、双指物理阻尼滚轮、0.5x–4.0x 双向捏合缩放、可拖拽贴边悬浮球与全局控台、粘滞修饰键 PC 快捷键条。
- **电脑反控手机（免 Root）**：内置 Android 前台 `MediaProjection` 录屏服务 + `AccessibilityService` 无障碍手势与系统导航键（返回 / 主页 / 多任务）注入。
- **智能型号识别**：自动读取本机真实机型名称并同步至局域网广播。

### 3. 全场景免驱组网与外网生态
- **局域网零配置直连**：UDP 自动发现与低延迟局域网直连。
- **免服公网直连（零自建服务器）**：
  - **EasyTier 节点池**：内置社区节点实时自动优选与本机握手测速，固定房间码（`easytier-room.json`）、节点故障自动转移、重启自动恢复。
  - **iroh P2P**：同时支持 **永久固定直连**（`MRN-P2P-<EndpointId>@<relay>`，持久化私钥与宿主 QUIC 证书指纹、重启自动恢复）和 **随机打洞（临时不保存）**。
- **自建中继 & 虚拟网生态**：单二进制自建信令/QUIC 中继节点（9 位设备码），内置联动 Tailscale / ZeroTier / NetBird / 纯用户态 WireGuard（`.conf` 导入）；已保存设备支持自定义备注名与最多 6 条历史路径智能容灾回退。
- **后台自愈守护（Watchdog）**：定时巡检外网通道与 WireGuard 隧道，断连自动退避重启并保持原固定码。

### 4. 安全与全能工具箱（全部内置，零外部插件）
- **多重认证与安全锁**：支持 6 位临时密码、自定义固定密码（热更新）、来访人工弹窗审批、QUIC 证书 SHA-256 指纹固定；支持 Argon2 PIN 客户端锁屏（拦截敏感 IPC、关闭 PiP、挂起墙钟超时自动锁屏）。
- **局域网唤醒（WoL）**：局域网发现与远控连接自动学习主机 MAC 并持久化，支持设备卡片一键发送多网段广播魔术包及手动编辑 MAC。
- **双向流式文件快传**：支持大文件断点续传与 SHA-256 校验、自定义热更新快传目录（桌面/Android 均支持）、远端目录浏览与过期临时文件自动回收配额保护。
- **音频、终端与内网穿透**：WASAPI / PulseAudio 远端声音回传、麦克风透传、内置 `portable-pty` + `xterm.js` SSH 终端、基于当前 QUIC 隧道的 TCP 端口转发与 SOCKS5 代理、自定义宏键盘。

---

## 工作区结构

| 模块 | 说明 |
|---|---|
| `crates/miryn-proto` | 冻结的跨端通信协议契约（向后兼容 `bincode` 帧、HMAC 鉴权、音视频/输入/SSH/文件传输消息） |
| `crates/miryn-transport` | `quinn` QUIC 传输引擎、持久化服务端 TLS 身份、MTU 自适应与多流隔离 |
| `crates/miryn-media` | Windows DXGI / Media Foundation H.264、Linux X11/Wayland 采集、输入注入、VDD 与 WoL |
| `crates/miryn-mesh` | 免驱组网适配层（EasyTier / Tailscale / ZeroTier / NetBird / WireGuard） |
| `crates/miryn-ssh` | 内置 PTY 终端宿主与 QUIC 双向流转发 |
| `crates/miryn-host` | 嵌入式被控宿主核心、认证与直连探测、局域网发现、iroh/EasyTier 桥接、流式文件与音视频服务 |
| `crates/miryn-server` | 单二进制自建控制面（Axum + SQLite）与 QUIC 中继服务端 |
| `apps/desktop` | Tauri v2 + React 18 桌面端（Windows / Linux）与 Android 移动端统一客户端 |

---

## 快速构建与测试

### 1. 运行全工作区测试与静态检查
```powershell
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked
```

### 2. 构建桌面端前端与 Windows 便携版
```powershell
pnpm --dir apps/desktop build
cargo build --release -p miryn-desktop
```

### 3. 构建正式签名 Android APK（ARM64-v8a）
```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\build-android.ps1
```
产物输出至 `dist/android/Miryn-android-arm64.apk`（详见 [docs/ANDROID_SIGNING.md](docs/ANDROID_SIGNING.md)）。

### 4. 部署自建中继服务端（Docker）
```bash
docker compose -f deploy/docker-compose.yml up -d
```

---

## 文档索引
- 架构与模块参考：[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
- 完整使用与部署指南：[docs/MIRYN_GUIDE.md](docs/MIRYN_GUIDE.md)
- Android 签名与打包规范：[docs/ANDROID_SIGNING.md](docs/ANDROID_SIGNING.md)
