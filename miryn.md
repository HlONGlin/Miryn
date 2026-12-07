# Miryn · 多智能体协同工程策划与执行蓝图（Agent Execution Spec）

> **致执行总控 Agent（Local Gemini）**：本文档是 **Miryn** 项目的最高工程规范。你担任本项目的**首席架构师与总控编排者（Lead Agent）**，负责拆解任务、冻结跨模块接口、调度协作模型（**GPT**，具体调用入口由用户提供）、执行本地编译与测试校验，并把控最终交付质量。严格遵循下述约束，禁止擅自发散需求或引入违背约束的第三方代码。

---

## 1. 核心定位与刚性约束（Non-Negotiables）

在编写第一行代码前，所有参与协作的 AI 必须严格遵守以下红线：

- **产品定位**：面向 **Windows + Linux 双端** 的高性能双模远程桌面与免驱异地组网客户端，内置同隧道 SSH 终端，追求**极简、零门槛、开箱即用**。
- **彻底洁净室自研（Clean-Room）**：
  - 仅参考 RustDesk 的产品交互与工程思路，**严禁复制或引入任何 RustDesk 源码（规避 AGPL-3.0 传染风险）**。
  - **严禁内嵌 ZeroTier 源码或 SDK（规避 BSL 1.1 商用限制）**，ZeroTier 仅允许通过外部本地 HTTP API 对接。
- **品牌与 UI 红线**：
  - 全项目仅使用 **`Miryn`** 英文名，**严禁出现任何中文品牌副名**，**严禁在 UI 界面中展示任何版本号**。
  - 客户端采用原生满屏视口，左上角仅保留**唯一一枚 V5-C Logo**，右上角仅保留**唯一一枚昼夜切换按钮**。
  - **白天模式（极简素白）**严禁添加彩色氛围背景光晕或花哨渐变；毛玻璃质感仅克制地用于悬浮条、`Ctrl+K` 弹窗与抽屉。
- **平台收敛**：仅支持 **Windows 10/11** 与 **Linux（X11 / Wayland / Headless）**，彻底放弃 macOS 与移动端适配代码。
- **组网范围收敛**：仅支持主流开放组网（**EasyTier 默认内置 + 原生 WireGuard + Tailscale/Headscale + ZeroTier + NetBird**）与**自研服务器模式**，不考虑闭源商用组网软件。

---

## 2. 双 AI 协同分工协议（Local Gemini × GPT）

采用 **“接口冻结 → 并发派发 → 编译闭环”** 的工作流：

### 2.1 角色矩阵

| 维度 | Local Gemini（总控 / 架构 / 集成） | GPT（专项攻坚 / 模块实现） |
| :--- | :--- | :--- |
| **核心职责** | 维护全局上下文、设计目录与 Trait 契约、编写胶水层与状态机、运行本地 `cargo`/`pnpm`/`docker` 校验、修复集成冲突 | 编写高复杂度孤立算法、底层系统 API/FFI 封装、精细化前端组件与 CSS 样式、单元测试生成与疑难报错诊断 |
| **主导模块** | `Cargo.toml` 工作区架构、`miryn-proto` 协议契约、`miryn-server` 控制面路由、Tauri IPC 桥接、端到端集成与部署脚本 | Windows DXGI/NVENC/SendInput 底层实现、Linux PipeWire/XShm/VA-API 底层实现、QUIC ABR 码控与 PMTUD 算法、React 视觉组件精修 |
| **权限边界** | 拥有唯一的代码合入权与接口修改权 | **严禁擅自修改 `miryn-proto` 公共 Trait 与结构体签名**，仅在指定文件路径内交付实现 |

### 2.2 Gemini 调用 GPT 的标准交接格式（Handoff Contract）

每次调用 GPT 编写子模块时，必须传递严格封装的上下文数据包：
1. **目标文件路径**（如 `crates/miryn-media/src/capture/windows_dxgi.rs`）。
2. **已冻结的 Rust Trait / TypeScript Interface 定义**（直接贴出源码）。
3. **输入输出契约与边界条件**（例如：必须支持 100ms 硬编自检失败静默降级、必须编译通过 `#[cfg(target_os = "windows")]`）。
4. **禁止事项**（不引入未在 `Cargo.toml` 声明的冷门 Crate、不留 `todo!()` 占位）。
5. **验收闭环**：GPT 返回代码后，由 Lead Agent 写入本地文件并立即执行 `cargo check` / `cargo test` / `pnpm build`；若编译报错，将精准的 `rustc` / `tsc` 错误栈回传给 GPT 进行定向修复，**最多循环 3 次**，超过则由 Lead Agent 接管重构。

---

## 3. 技术栈与 Monorepo 工程拓扑

服务端与客户端统一采用 **Rust Cargo Workspace** 共享协议层，前端采用 **Tauri v2 + React + TypeScript + Tailwind CSS**。

### 3.1 技术选型清单

| 层级 | 技术栈 | 工程选型理由 |
| :--- | :--- | :--- |
| **协议与核心引擎** | **Rust (Edition 2021)** + `tokio` + `quinn` + `serde` / `bincode` | 端到端共享 `miryn-proto` 强类型报文，零序列化错位；`quinn` 提供原生 QUIC 多流与 Datagram |
| **内嵌免驱组网** | **EasyTier**（`--no-tun` 纯用户态模式）+ `boringtun`（WireGuard） | 默认免虚拟网卡驱动、免 UAC、不与代理软件冲突；优先支持 Tauri Sidecar 托管 `easytier-core --no-tun` 配合本地 RPC 管控，同时预留 Crate 直连 Feature |
| **桌面端框架** | **Tauri v2** + **React 18** + **TypeScript** + **Tailwind CSS** + `lucide-react` | 包体积小（<15MB）、双端一致；WebGPU / Canvas2D 负责视频流渲染；`xterm.js` 渲染内置 SSH 终端 |
| **极简服务端** | **Rust (`axum` + `sqlx` SQLite)** + **QUIC 中继** | 编译为单一二进制文件 + 内置 SQLite，无需安装 PostgreSQL/Redis，支持单容器一键部署 |

### 3.2 标准目录结构

```text
miryn/
├── Cargo.toml                         # Rust Workspace 根配置
├── crates/
│   ├── miryn-proto/                   # [冻结契约] 公共报文、设备模型、鉴权与 Trait 定义
│   ├── miryn-transport/               # 双模传输引擎（QUIC多流、PMTUD、免重复加密、路由优选）
│   ├── miryn-mesh/                    # MeshProvider 实现（EasyTier免TUN、Tailscale/ZeroTier/NetBird本地API、WireGuard）
│   ├── miryn-media/                   # 跨平台屏幕采集、硬编/软编降级、输入注入、VDD联动、Mock后端
│   ├── miryn-ssh/                     # 基于 QUIC 逻辑流的内置 SSH 服务端与客户端转发器
│   └── miryn-server/                  # 单二进制服务端（Axum控制面 + SQLite + QUIC中继 + 打洞信令）
├── apps/
│   └── desktop/                       # Tauri v2 桌面端（Windows + Linux）
│       ├── src-tauri/                 # Rust 宿主进程（系统托盘、IPC命令、服务守护、WOL代发）
│       ├── src/                       # React + TS + Tailwind 前端（极简素白 & 曜石琉璃双色 UI）
│       │   ├── assets/logo-v5c.svg    # 定稿 V5-C 切面棱柱 Logo
│       │   ├── theme/tokens.css       # 双色 CSS 变量体系
│       │   ├── components/            # 侧边栏、设备表/卡片、Ctrl+K弹窗、悬浮HUD、SSH终端、组网抽屉
│       │   └── stores/                # Zustand 状态管理
│       └── package.json
├── deploy/
│   ├── Dockerfile                     # 单容器极简镜像（控制面 + QUIC中继 + EasyTier私有中继）
│   ├── docker-compose.yml             # 生产级单机部署编排
│   ├── install-linux.sh               # Linux 一键安装与 systemd 注册脚本
│   └── windows/                       # MSI 打包与 SYSTEM 服务配置
└── docs/
    └── ARCHITECTURE.md                # 自动生成的接口与联调说明
```

---

## 4. 核心模块架构与接口契约（先冻结再编码）

### 4.1 统一组网适配契约（`miryn-mesh`）

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LinkQuality {
    LanDirect { rtt_ms: u32 },
    MeshP2P { provider: MeshKind, rtt_ms: u32 },
    MeshRelay { provider: MeshKind, rtt_ms: u32 },
    ServerP2P { rtt_ms: u32 },
    ServerRelay { node: String, rtt_ms: u32 },
}

#[async_trait::async_trait]
pub trait MeshProvider: Send + Sync {
    fn kind(&self) -> MeshKind; // EasyTier | Tailscale | ZeroTier | NetBird | WireGuard
    async fn is_available(&self) -> bool;
    async fn discover_peers(&self) -> anyhow::Result<Vec<MeshPeer>>;
    /// 返回是否底层已提供强加密隧道，用于通知传输层跳过应用层重复加密
    fn is_encrypted_tunnel(&self) -> bool { true }
    /// 纯用户态模式下直接建立虚拟 TCP/UDP 流，无需系统 TUN 网卡
    async fn dial_peer(&self, peer_id: &str, port: u16) -> anyhow::Result<Box<dyn AsyncTransport>>;
}
```

- **EasyTier（默认内置）**：以 `--no-tun` 纯用户态拉起，支持 UDP/TCP/WS 多协议抗国内运营商 QOS；自动同步同网段节点并支持端口映射直连媒体流。
- **Tailscale / Headscale**：读取本机 `tailscaled` LocalAPI（Linux `/var/run/tailscale/tailscaled.sock`，Windows 命名管道 `\\.\pipe\ProtectedPrefix\Administrators\Tailscale\tailscaled`），提取 `Self` 与 `Peer` 列表及 `Direct/DERP` 状态。
- **ZeroTier**：仅读取本地 `authtoken.secret` 并请求 `http://127.0.0.1:9993/network` 获取成员虚拟 IP。
- **NetBird / WireGuard**：NetBird 对接本地守护接口；WireGuard 通过 `boringtun` 解析标准 `.conf` 实现用户态直连。
- *UI 呈现*：EasyTier 与服务器模式默认无感运行；其余外部组网生态收纳在「设置 → 外部组网联动」开关中。

### 4.2 双模传输引擎与 QUIC 多流协议（`miryn-transport`）

- **链路并行优选（Happy Eyeballs）**：并行探测 `同局域网 IP → 内嵌 EasyTier → 已启用的外部组网虚拟 IP → 服务器协助打洞 → 自研 QUIC 中继`，毫秒级锁定最低延迟通道，并在中途丢包 > 5% 或断连时执行 QUIC Connection Migration 平滑热切。
- **QUIC 多流隔离**：
  - `BiStream 0`：控制信令（鉴权、分辨率协商、VDD 控制、剪贴板、链路状态心跳）。
  - `Datagram / UniStream 1`：视频流（优先 QUIC Datagram 承载实时帧 + 关键帧可靠重传）。
  - `UniStream 2`：音频流（Opus 低延迟编码）。
  - `BiStream 3`：键鼠输入事件（最高调度优先级）。
  - `BiStream 4+`：文件快传流（断点续传）与 **内置 SSH 终端隧道流**。
- **国内网络专项调优**：
  - **MTU 自适应收敛**：经过虚拟组网隧道时，强制将 QUIC 最大 UDP 载荷收敛至 `1180–1200` 字节，防止 IP 层分片。
  - **免重复加密**：检测到底层 `MeshProvider::is_encrypted_tunnel() == true` 时，自动切换为轻量鉴权校验。
  - **前瞻式码控**：当链路从 `P2P` 跌落至 `Relay` 时，10ms 内通知媒体层主动下调码率与帧率。

### 4.3 Windows & Linux 双端媒体与系统引擎（`miryn-media`）

必须通过条件编译隔离平台代码，并提供 `mock` 特性用于无桌面/无显卡环境下的 CI 编译测试：

| 能力模块 | Windows 实现 (`#[cfg(target_os = "windows")]`) | Linux 实现 (`#[cfg(target_os = "linux")]`) |
| :--- | :--- | :--- |
| **屏幕采集** | DXGI Desktop Duplication（零拷贝路径优先） | 启动自动检测 `XDG_SESSION_TYPE`：X11 走 `XShm`；Wayland 走 `PipeWire + xdg-desktop-portal`；无桌面自动标记 `Headless` |
| **硬件编码** | `NVENC → Intel QSV → AMD AMF → OpenH264 软编`（100ms 探针超时静默降级） | `VA-API → NVENC → OpenH264 软编` |
| **画质模式** | `4:4:4 锐利文字` 与 `4:2:0 流畅高刷`（最高 120Hz）动态切换 | 同左 |
| **输入注入** | `SendInput` API；安装版拆分为 `SYSTEM` 守护服务 + 当前会话桌面代理，穿透 UAC 与锁屏 | X11 走 `XTest`；Wayland 走 `libei / uinput`；统一键位映射 |
| **无显示器与隐私** | 安装版集成 Virtual Display Driver (VDD) 控制接口，动态创建虚拟屏并支持隐私黑屏 | 支持挂载 `Xorg Dummy` 虚拟显示，或直接进入内置 SSH 终端 |
| **WOL 远程唤醒** | 局域网内任意同账号在线节点向目标 MAC 广播 UDP 9 端口魔术包 | 同左 |

---

## 5. UI / UX 设计规范与定稿视觉资产

### 5.1 配色令牌（`apps/desktop/src/theme/tokens.css`）

```css
/* 默认：白天模式 · 极简素白（严禁彩色背景光晕） */
:root[data-theme="light"] {
  --bg-canvas: #F8F9FA;
  --bg-sidebar: #F3F4F6;
  --bg-surface: #FFFFFF;
  --bg-surface-hover: #F9FAFB;
  --bg-glass: rgba(255, 255, 255, 0.86); /* 仅用于悬浮条、Ctrl+K、抽屉 */
  --border-subtle: #E4E4E7;
  --border-strong: #D4D4D8;
  --text-primary: #18181B;
  --text-secondary: #52525B;
  --text-muted: #71717A;
  --accent-primary: #18181B;
  --accent-primary-text: #FFFFFF;
  --brand-blue: #0284C7;
  --status-online: #10B981;
  --status-relay: #F59E0B;
  --status-offline: #A1A1AA;
}

/* 黑夜模式 · 曜石琉璃 */
:root[data-theme="dark"] {
  --bg-canvas: #090A0D;
  --bg-sidebar: #0D0F14;
  --bg-surface: rgba(24, 27, 34, 0.72);
  --bg-surface-hover: rgba(34, 38, 48, 0.85);
  --bg-glass: rgba(17, 19, 24, 0.78);
  --border-subtle: rgba(255, 255, 255, 0.08);
  --border-strong: rgba(255, 255, 255, 0.14);
  --text-primary: #F4F4F5;
  --text-secondary: #A1A1AA;
  --text-muted: #71717A;
  --accent-primary: #F4F4F5;
  --accent-primary-text: #090A0D;
  --brand-blue: #38BDF8;
  --status-online: #34D399;
  --status-relay: #FBBF24;
  --status-offline: #52525B;
}
```

### 5.2 定稿 Logo 资产（`V5-C · 切面棱柱`，`apps/desktop/src/assets/logo-v5c.svg`）

```xml
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64" fill="none">
  <path d="M11 16C11 13.7909 12.7909 12 15 12H20.5L32 33.5L28 41.5L20 26.5V52H11V16Z" fill="currentColor"/>
  <path d="M11 16C11 13.7909 12.7909 12 15 12H16.5V52H11V16Z" fill="currentColor" opacity="0.82"/>
  <path d="M20.5 12L32 33.5L28 41.5L24.2 34.4L20.5 12Z" fill="#000000" opacity="0.16"/>
  <path d="M34.2 29.2L43.5 12H49C51.2091 12 53 13.7909 53 16V52H44V26.5L38.2 36.8L34.2 29.2Z" fill="var(--brand-blue, #0284C7)"/>
  <path d="M44 26.5L53 16V52H44V26.5Z" fill="#000000" opacity="0.14"/>
  <path d="M34.2 29.2L43.5 12H46.5L38.2 36.8L34.2 29.2Z" fill="#FFFFFF" opacity="0.14"/>
</svg>
```

### 5.3 页面与交互清单

1. **主控台（Devices）**：左侧 `236px` 固定栏（顶部唯一 V5-C Logo + `Miryn`、导航、底部本机设备码卡片）；顶部精简栏（居中 `Ctrl+K` 指令栏、右侧网络状态胶囊 + 唯一日月切换按钮）；主体区默认**精密列表视图**（支持切换卡片视图），包含远程桌面、SSH 终端与离线 WOL 唤醒按钮。
2. **沉浸式远程桌面会话**：全屏视频画布 + 顶部毛玻璃悬浮控制条（`4:4:4 锐利文字`、`自适应虚拟屏 (VDD)`、`隐私黑屏`、`文件快传浮窗`、`全链路延迟拆解 HUD`、断开按钮）。
3. **内置 SSH 终端**：内嵌 `xterm.js`，复用同一条组网/中继隧道。
4. **节点与单容器部署页**：展示自建节点状态与一键复制单行 `docker run` 部署命令。
5. **偏好设置页**：画质预设、Windows/Linux 窗体风格、系统托盘行为、以及折叠收纳的外部组网生态开关。

---

## 6. 分阶段一键构建流水线（Phase 0 – Phase 5）

**上一阶段验证门禁未通过前，禁止进入下一阶段：**

- **Phase 0：环境探测与骨架搭建（Lead: Gemini）**
  - 检查 `rustc`、`cargo`、`node`/`pnpm`、`docker`；初始化 Cargo Workspace 与 Tauri v2 + React/Tailwind 项目；落盘 `logo-v5c.svg` 与 `tokens.css`。
  - *门禁*：`cargo metadata --no-deps` 与 `pnpm --dir apps/desktop build` 均退出码为 `0`。
- **Phase 1：契约冻结与单二进制服务端（Lead: Gemini ｜ Assist: GPT）**
  - Gemini 冻结 `miryn-proto`；派发 GPT 编写 `miryn-server` SQLite Migration 与 `quinn` QUIC 中继；Gemini 整合 Axum 控制面。
  - *门禁*：`cargo test -p miryn-proto -p miryn-server` 全绿；本地 curl 完成设备注册与心跳。
- **Phase 2：双模传输引擎与免驱组网层（Lead: Gemini ｜ Assist: GPT）**
  - Gemini 定义 `MeshProvider` / `TransportEngine`；派发 GPT 实现 Happy Eyeballs 优选、MTU 动态收敛、EasyTier `--no-tun` 托管及 Tailscale/ZeroTier/WireGuard 适配器。
  - *门禁*：回环集成测试验证 Server Relay 与直连双路径均能建立 QUIC 多流并收发测试帧。
- **Phase 3：Windows + Linux 媒体引擎与内置 SSH（Lead: Gemini ｜ Assist: GPT）**
  - Gemini 搭建调度框架与 `mock` 采集器；分批派发 GPT 实现 Win (DXGI/NVENC/SendInput/VDD)、Linux (X11/Wayland/VA-API) 及 PTY SSH / WOL 模块。
  - *门禁*：`cargo check --workspace` 无报错；`mock` 采集器跑通 60fps 编解码测试；PTY 通道正常执行命令回显。
- **Phase 4：桌面端高保真 UI 与 Tauri IPC 联调（Lead: Gemini ｜ Assist: GPT）**
  - 派发 GPT 按第 5 章规范交付 React 组件；Gemini 编写 `src-tauri` IPC、16px 系统托盘与快捷键并完成前后端联调。
  - *门禁*：`pnpm --dir apps/desktop tauri build --debug` 构建成功，界面严格符合品牌与双色视觉红线。
- **Phase 5：极简部署封装与双端分发脚本（Lead: Gemini）**
  - 编写 `deploy/Dockerfile`（单容器整合 `miryn-server` + `easytier-core` + SQLite）、`deploy/docker-compose.yml`、`deploy/install-linux.sh` 与 Windows 打包配置。
  - *门禁*：`docker build -f deploy/Dockerfile .` 成功并可拉起容器正常监听。

---

## 7. 交付物验收总表（Definition of Done）

1. **服务端**：单一二进制 `miryn-server` + 一键启动 `deploy/Dockerfile` & `docker-compose.yml`（内置 SQLite）。
2. **Windows 端**：免安装绿色便携版 `Miryn-portable.exe`（免 TUN 零权限运行）及标准安装配置（支持 SYSTEM 服务与锁屏穿透）。
3. **Linux 端**：静态/轻量二进制 `miryn` + `install-linux.sh`（自动适配 X11/Wayland 与 Headless SSH）。
4. **合规与视觉审查**：确认无 AGPL/BSL 源码拷贝、前端无中文品牌名与版本号、V5-C 图标全端统一。

---

## 附录：首轮启动指令（直接发给本地 Gemini Agent）

> 请阅读项目根目录的 `MIRYN_AGENT_BLUEPRINT.md`，你作为本项目的 Lead Agent（首席架构师与总控编排者）严格按规范执行开发。
>
> 协作模型 **GPT** 的调用方式如下：`【在此填入你的 GPT CLI / API / MCP 工具名】`。
>
> 请先执行 **Phase 0（环境探测与骨架搭建）**，完成环境检查后向我汇报探测结果与下一步派发给 GPT 的任务清单，确认无误后开始自动推进各阶段构建与测试闭环。