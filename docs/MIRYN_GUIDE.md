# Miryn 使用与部署完全指南

> **Miryn** 是一款面向 **Windows 10/11** 与 **Linux（X11 / Wayland / Headless）** 双端的高性能双模远程桌面与免驱异地组网客户端，内置同隧道 SSH 终端与双向文件快传，坚持彻底洁净室自研与开箱即用体验。

---

## 目录

1. [系统架构与核心原理图解](#1-系统架构与核心原理图解)
2. [5 分钟快速上手](#2-5-分钟快速上手)
3. [主控台与核心功能全图解](#3-主控台与核心功能全图解)
   - [3.1 双色视觉、我的设备与智能快速直连条](#31-双色视觉我的设备与智能快速直连条)
   - [3.2 免自建服务器三大直连方案（局域网发现 · EasyTier 免服房间 · 虚拟 IP 直连）](#32-免自建服务器三大直连方案局域网发现--easytier-免服房间--虚拟-ip-直连)
   - [3.3 Ctrl+K 极速指令面板与跨服设备码](#33-ctrlk-极速指令面板与跨服设备码)
   - [3.4 桥接与组网方案选择（默认双向被控 · 临时密码 · 弹窗审批）](#34-桥接与组网方案选择默认双向被控--临时密码--弹窗审批)
   - [3.5 免驱异地组网与网络抽屉](#35-免驱异地组网与网络抽屉)
   - [3.6 沉浸式远程桌面与悬浮控制台](#36-沉浸式远程桌面与悬浮控制台)
   - [3.7 双向文件快传与断点续传](#37-双向文件快传与断点续传)
   - [3.8 内置同隧道 SSH 终端](#38-内置同隧道-ssh-终端)
   - [3.9 节点管理与单容器部署页](#39-节点管理与单容器部署页)
   - [3.10 偏好设置、托盘与外部组网联动](#310-偏好设置托盘与外部组网联动)
4. [服务端与被控端部署指南](#4-服务端与被控端部署指南)
5. [快捷键、环境变量与安全加固速查](#5-快捷键环境变量与安全加固速查)
6. [常见问题排查（FAQ）](#6-常见问题排查faq)

---

## 1. 系统架构与核心原理图解

### 1.1 全局拓扑结构

Miryn 由**单二进制服务端（`miryn-server`）**、**跨平台被控宿主（`miryn-host` 或桌面端内嵌宿主）**与**双端桌面客户端（`Miryn`）**组成，全部共享同一套冻结协议契约 `miryn-proto`：

```mermaid
flowchart LR
    subgraph Client["主控端 (Windows 10/11 · Linux)"]
        UI["Miryn Desktop (Tauri v2 + React + xterm.js)"]
        HostInApp["可选内嵌被控宿主 (一键允许被控)"]
        MeshC["免驱组网引擎 (EasyTier --no-tun / Tailscale / ZeroTier / NetBird / WireGuard)"]
        UI <--> MeshC
        UI <--> HostInApp
    end

    subgraph Server["公网 / 自建节点 (miryn-server 单二进制 + SQLite)"]
        API["Axum HTTP 控制面 :8787 (Bearer Token 鉴权 + 证书指纹库 + 长轮询信令)"]
        Relay["Quinn QUIC 中继 :14433 (双向多流 + Datagram)"]
        DB[("SQLite miryn.db")]
        API <--> DB
    end

    subgraph Target["被控主机 (Windows 10/11 · Linux X11/Wayland/Headless)"]
        Host["miryn-host / 桌面内嵌宿主 :14434"]
        Cap["屏幕采集 (DXGI / X11 ffmpeg / Mock) + JPEG 压缩"]
        Inp["键鼠注入 (SendInput / 持久化 xdotool)"]
        PTY["内置 PTY 终端 (ConPTY / Linux PTY)"]
        File["流式双向文件服务 (SHA-256 + 断点续传)"]
        Host --- Cap
        Host --- Inp
        Host --- PTY
        Host --- File
    end

    Client -- "1. 注册 / 心跳 / 打洞信令 (HTTP + Bearer)" --> API
    Target -- "长轮询 pending (?wait_ms=25000) & 上报 TLS 指纹" --> API
    Client == "2a. 优先直连 (LAN / Mesh QUIC + Cert Pinning)" ==> Host
    Client -. "2b. NAT 穿透兜底 (QUIC Relay 多流转发)" .-> Relay
    Host -. "自动接入中继配对 (RelayRole::Host)" .-> Relay
```

### 1.2 双模建连、证书固定与信令时序

```mermaid
sequenceDiagram
    autonumber
    participant C as Miryn 主控端
    participant S as miryn-server (:8787 / :14433)
    participant H as 被控端 (miryn-host :14434)

    H->>S: POST /api/v1/devices/register (上报设备码/局域网 IP/端口)
    H->>S: POST /api/v1/devices/{id}/cert (上报自签 TLS 证书 SHA-256 指纹)
    H->>S: GET /api/v1/signaling/pending/{id}?wait_ms=25000 (长轮询挂起)

    C->>S: POST /api/v1/signaling/punch (请求连接目标设备)
    S-->>C: 返回候选地址 (LAN/Mesh) + 签名 RelayTicket + 证书指纹
    S-->>H: 毫秒级唤醒长轮询 (~1.5ms)，下发同一份 RelayTicket

    alt 局域网 / 组网虚拟 IP 可直达 (Happy Eyeballs)
        C->>H: Direct QUIC 握手 (强制校验对端证书 SHA-256 Pinning)
        C->>H: 共享 MIRYN_ACCESS_KEY 双向挑战认证
    else 处于严格 NAT / 跨公网隔离
        par 双向并发接入公网 QUIC 中继
            C->>S: QUIC 连接 :14433 (RelayRole::Client + Ticket)
        and
            H->>S: QUIC 连接 :14433 (RelayRole::Host + Ticket)
        end
        S-->>C: 透明桥接双向多流 & Datagram
        C->>H: 共享 MIRYN_ACCESS_KEY 双向挑战认证
    end

    C<->H: 独立多流复用：0x01 桌面/输入/剪贴板 · 0x02 SSH PTY · 0x03~0x05 双向文件 · 0x06 音频
```

---

## 2. 5 分钟快速上手

### 第一步：准备或连接服务端节点

你可以直接使用已部署好的 `miryn-server` 控制面地址（例如 `http://<服务器IP>:8787`），或按[第 4 章](#4-服务端与被控端部署指南)在自己的云服务器上用单二进制或 Docker 一键启动。

### 第二步：启动 Miryn 桌面客户端并配置节点

1. 启动桌面客户端（Windows 直接运行 `Miryn.exe` / `Miryn-portable.exe`，Linux 运行 `miryn`）。
2. 进入左侧导航 **「节点与部署」**：
   - 填写 **节点控制地址**（如 `http://8.133.212.142:8787`）
   - 填写 **设备访问密钥**（用于控端与被控端之间端到端身份认证，对应 `MIRYN_ACCESS_KEY`）
   - 如服务端开启了 `MIRYN_API_TOKEN`，填写 **服务端 API 令牌**
   - 点击 **「测试并保存连接」**，配置会自动持久化保存到本机应用数据目录，下次启动免重复输入。

### 第三步：默认双向被控与一键桥接连接

- **默认开启本机被控**：桌面端启动后默认处于「可被远控」状态，左下角本机设备码卡片自动展示 **9 位本机设备码**、**6 位随机临时密码**（支持一键复制与刷新）以及 **允许被控** 快捷开关，对方输入你的设备码即可发起桥接。
- **输入设备码并选择组网桥接**：点击设备列表中的 **「远程桌面」** / **「SSH」**，或在 **`Ctrl+K`** 中输入同服 9 位设备码（如 `518 204 901`）或跨服设备码（如 `518204901@8.133.212.142:8787`），弹出 **「桥接与组网方案选择」** 面板后选择组网路线与验证方式（临时密码 / 固定密钥 / 请求对方桌面弹窗同意）即可秒级连接。

---

## 3. 主控台与核心功能全图解

### 3.1 双色视觉、我的设备与智能快速直连条

Miryn 提供 **白天模式（极简素白）** 与 **黑夜模式（曜石琉璃）** 两套配色，右上角保留唯一一枚昼夜切换按钮，左上角保留唯一一枚 V5-C 切面棱柱标识，且 Windows 桌面版全构建均启用纯 GUI 子系统并为所有后台子进程设置 `CREATE_NO_WINDOW`，双击启动或运行期间**零黑色控制台弹窗**：

- **顶部工具栏**：居中为 `Ctrl+K` 指令搜索框，右侧依次为网络状态胶囊、昼夜切换按钮与原生窗口控制按钮。
- **智能快速直连条（无需自建服务器即可开箱直连）**：位于设备列表上方，单行智能输入框会实时识别你输入的目标类型并显示徽标——无论是 **局域网/虚拟网 IP**（如 `100.64.0.12`、`192.168.1.16:14434`）、**IPv6 地址**（`[240e:...]:14435`）、**EasyTier 免服房间码**（`MRN-ROOM-...`）还是 **9 位设备码 / 跨服设备码**（`id@server`），回车即可直达桥接面板；下方紧凑胶囊栏实时汇报局域网自动发现台数、免服房间一键开关与外部组网邻居状态。
- **筛选与视图切换**：支持按 **全部 / 在线 / 离线** 筛选，并支持在 **精密列表** 与 **卡片视图** 之间一键切换。
- **设备操作**：
  - 在线桌面设备：提供 **远程桌面** 与 **SSH** 入口；
  - 无桌面服务器（Linux Headless）：自动识别并突出 **SSH 终端** 入口；
  - 离线设备：支持通过同局域网在线节点代发 UDP 9 端口 **WOL 唤醒** 魔术包。

![Miryn 白天模式主控台与智能快速直连条（实时识别虚拟网 IP）](images/01-devices-light.png)

![Miryn 黑夜模式主控台与已开启的免服房间胶囊](images/02-devices-dark.png)

---

### 3.2 免自建服务器三大直连方案（局域网发现 · EasyTier 免服房间 · 虚拟 IP 直连）

即使**没有购买或部署任何 `miryn-server` 服务器**，Miryn 桌面端仍可通过以下三大方案直接实现局域网与跨异地双 NAT 互控：

1. **方案 A：局域网智能自动发现（UDP `14436` + 证书固定）**
   - 所有 Miryn 桌面端与 `miryn-host` 均自动参与局域网 UDP `14436` 广播发现（针对 Windows 多网卡与 Clash/Mihomo TUN / Hyper-V 场景按物理网卡子网定向广播，1ms 内发现邻居）；
   - 同局域网的设备自动出现在 **「我的设备」** 列表中，并附带真实 RTT 与 `SHA-256` 证书指纹，无需服务器即可直接点击 **远程桌面 / SSH**，通过 **6 位临时密码** 或 **请求对方弹窗同意** 完成加密直连。
2. **方案 B：双引擎免服异地房间（EasyTier 公益节点池随机优选 + `iroh` 永不停服兜底）**
   - **被控端**：点击快速直连条的 **「开启免服房间」**，Miryn 自动从自定义/在线订阅 EasyTier 节点池中**随机抽样并发测活优选**；若无 `easytier-core` 或所有公益节点不可达，自动无缝切换至内置纯 Rust **`iroh` P2P 引擎（Mainline DHT + 全球多活 443 中继）**，彻底杜绝因单一公益节点停服导致的开房失败；
   - **即时分享**：开启后同时生成可一键复制的 **即时连接指令码**（`MRN-ROOM-...` / `MRN-P2P-...`）与 **`miryn://connect?...` 即时链接**，并支持随时点击 **「换节点」** 重新抽样切换；
   - **主控端**：将指令码或 `miryn://` 链接直接粘贴到快速直连条或 `Ctrl+K`，在桥接面板中核对远端 **SHA-256 指纹前 12 位**（拨号时强制固定此证书），再输入 6 位临时密码或发起 45 秒桌面弹窗同意，即可跨越异地双 NAT 直接控屏、SSH 与双向传文件，断开后自动释放全部通道零残留。
3. **方案 C：复用已有组网虚拟 IP / 直连 IPv4·IPv6 拨号**
   - 本机已加入的 **Tailscale / ZeroTier / NetBird / WireGuard** 邻居会自动出现在设备列表中并开放 **远程桌面 / SSH** 按钮；
   - 也可直接在快速直连条或 `Ctrl+K` 中输入任意 `IP` / `IP:端口` / `[IPv6]:端口`（默认端口 `14435`），Miryn 自动通过 `DIRECT_PROBE` 实时探测对方主机名、系统、指纹与审批能力，免配置服务器即刻连接。

![EasyTier 公共节点免服房间桥接面板（含自定义引导节点、TOFU 指纹固定与双鉴权）](images/12-serverless-room-modal.png)

---

### 3.3 Ctrl+K 极速指令面板与跨服设备码

在任意非锁定快捷键页面按下 **`Ctrl + K`**（或点击顶部搜索栏），即可呼出毛玻璃指令面板：

- 输入**设备名 / 系统名 / 模糊关键字**实时筛选设备，使用 `↑` / `↓` + `Enter` 直接发起连接或 WOL 唤醒；
- 直接输入 **9 位设备码**（如 `518204901` 或 `MRN-518-204-901`），按下 `Enter` 进入桥接方案选择弹窗；
- 支持 **跨服设备码**（如 `518204901@8.133.212.142:8787`），即使双方注册在不同自建节点，也能自动跨服寻址预探测并桥接；
- 按下 `Esc` 或点击遮罩区域关闭面板。

![Ctrl+K 全局快速连接与设备搜索面板](images/03-command-palette.png)

---

### 3.4 桥接与组网方案选择（默认双向被控 · 临时密码 · 弹窗审批）

发起连接前，Miryn 会先向目标节点执行一次约 `50ms` 的 **能力预探测（`POST /api/v1/bridge/preflight`）**，比对双方共同可用的组网通道，并弹出毛玻璃 **桥接与组网方案选择** 面板：

1. **可选组网方案**：
   - **智能自动优选（推荐）**：并行探测 `LAN 直连 → 外部组网 → 公网 QUIC 中继`，自动锁定最低延迟路径；
   - **局域网直连**：直连目标局域网 IP + QUIC 端口（强制 SHA-256 证书指纹 Pinning）；
   - **EasyTier 免驱临时桥接（`--no-tun`）**：双方检测到 `easytier-core v2.6.4`（Windows 需附带同目录 `Packet.dll` / `wintun.dll`）且节点配置了 `MIRYN_EASYTIER_PEER` 时自动亮起。由服务端签发一次性随机 `network_name + network_secret`，双方纯用户态临时组网打洞并映射 UDP 端口，断开会话后自动退出零残留；
   - **外部已有组网直连**：双方处于同一 **Tailscale / ZeroTier / NetBird / WireGuard** 网络时自动点亮，强制走虚拟 IP 并开启免重复加密；
   - **公网 QUIC 中继**：跳过直连试探，直接经 `miryn-server` `14433/UDP` 稳定穿透复杂 NAT 与企业防火墙。
2. **双模式身份验证**：
   - **密码验证**：支持目标主机的 **6 位临时随机密码**（左侧栏随时刷新，旧密码立即失效）或 **固定无人值守密钥**；
   - **请求对方弹窗同意**：无需密码，直接向被控端桌面推送 **「来访连接请求」** 弹窗（含 45 秒倒计时、来访设备名与当前链路标签），对方点击「同意连接」即刻放行。

![桥接与组网方案选择弹窗（支持跨服设备码、EasyTier 临时桥接与密码/弹窗双鉴权）](images/11-bridge-connect-modal.png)

---

### 3.5 免驱异地组网与网络抽屉

点击顶栏右侧的 **网络状态胶囊**，从右侧滑出毛玻璃网络与组网状态抽屉：

- **EasyTier Userspace（`--no-tun`）**：默认纯用户态免驱模式，不安装虚拟网卡驱动、不需要 UAC 管理员权限、不修改系统路由表，与本地代理软件零冲突；自动收敛隧道路径 MTU（`1192–1200 B`）避免运营商 UDP 分片。
- **链路调度策略**：`LAN 直连 → EasyTier / 外部组网 P2P (QUIC) → 边缘公网 QUIC 中继`，并在检测到直连回落至中继时自动触发 ABR 码率降档。
- **外部组网快捷开关**：支持随时一键联动本机已安装的 **Tailscale LocalAPI**、**ZeroTier 9993**、**NetBird** 与用户态 **WireGuard `.conf`**。

![右侧网络与免驱组网状态抽屉](images/04-network-drawer.png)

---

### 3.6 沉浸式远程桌面与悬浮控制台

点击设备的 **「远程桌面」** 后进入全视口远控画布，顶部配备半透明毛玻璃悬浮胶囊条：

| 控件 | 功能说明 |
| :--- | :--- |
| **状态胶囊** | 实时显示设备名、当前通路（`LAN 直连` / `公网中继`）、实时帧率与端到端总延迟 |
| **4:4:4 锐利** | 切换高清晰文字画质（适合代码/终端阅读）与高流畅 4:2:0 模式 |
| **自适应虚拟屏 VDD** | 通知被控端挂载/同步虚拟显示器或分辨率适配（Windows 探测 VDD 驱动，Linux 支持 `xrandr` 适配） |
| **隐私黑屏** | 遮蔽远端画面输出（Linux X11 自动执行 `xrandr --brightness 0.0` 物理调暗并在断开时自动恢复） |
| **缩放模式** | 在 **适应窗口**、**1:1 原始像素** 与 **真全屏** 之间切换，配合精确 Letterbox 坐标映射确保 4K 画面零鼠标偏移 |
| **键盘锁定** | 开启后锁定 `Ctrl+K` / `Esc` 等快捷键直接透传到远端主机，不再触发本地面板 |
| **剪贴板同步** | 支持一键推送本地剪贴板至远端，同时自动监听并同步远端剪贴板回本机 |
| **多屏切换** | 当远端主机存在多个显示器时自动出现屏幕选择器 |
| **性能 HUD** | 右下角半透明面板拆解展示 **采集 / 编码 / 网络 / 解码** 四段耗时、色彩采样与虚拟屏状态 |

![沉浸式远程桌面与悬浮胶囊、性能拆解 HUD](images/05-remote-desktop-hud.png)

> **跨主机实机远控抓屏效果（Windows 11 经 QUIC 实测拉取局域网 Debian 13 4K X11 桌面）**：

![Windows 11 跨主机实测拉取 Debian 13 Xorg 真实桌面](images/09-live-linux-desktop.jpg)

---

### 3.7 双向文件快传与断点续传

点击远控悬浮条的 **「文件快传」** 按钮打开传输浮窗，包含两个标签页：

1. **发送文件（本地 → 远端）**：
   - 支持直接拖拽文件或点击选择本地文件；
   - 原生桌面端采用 **Rust 磁盘流式 64 KiB 分片读写**，突破浏览器内存与 64 MiB 上限，支持大文件稳定传输；
   - 若网络中断导致传输未完成，远端保留 `.miryn.part` 临时文件，重传时自动从断点偏移继续；
   - 传输完成后两端自动校验 **SHA-256 哈希** 并提示远端落盘路径（Linux 默认 `/tmp/miryn-received/`，Windows 默认 `%TEMP%\miryn-received\`）。
2. **远端文件（远端 → 本地）**：
   - 一键浏览远端接收目录中的文件列表与大小；
   - 点击任意文件右侧 **「下载」** 即可通过同一 QUIC 通道拉回本机下载目录并完成 SHA-256 校验。

---

### 3.8 内置同隧道 SSH 终端

点击设备的 **「SSH」** / **「SSH 终端」** 即可直接打开内嵌 **`xterm.js`** 交互式终端：

- **同隧道免暴露 22 端口**：直接复用 QUIC 加密多流（`0x02` 通道），无论目标主机在局域网还是严格 NAT 之后（如公网中继穿透），均无需开放 SSH 22 端口；
- **真实跨平台 PTY**：Linux 宿主自动启动本地 Shell PTY，Windows 宿主自动启动 **ConPTY**，支持完整的命令回显、颜色转义、交互式程序（如 `top`/`vim`）与随窗口自适应的 `cols × rows` 终端尺寸同步；
- **快捷指令条**：顶栏提供常用诊断快捷按钮（`neofetch`、`ip a`、`top`、`ls`）与一键退出按钮。

![内置同隧道 xterm.js SSH 终端](images/06-ssh-terminal.png)

---

### 3.9 节点与部署三标签工作台（节点池 · 一键部署向导 · 外部组网傻瓜引导）

进入左侧 **「节点与部署」** 页面，顶部通过清晰的 3 标签切换覆盖全部组网与部署工作流：

1. **标签 1 · 节点连接与节点池**：
   - 顶部直观提示当前是否处于免服模式；下方一站式配置并测试 **节点控制地址**、**本机固定密码** 与 **服务端 API 令牌**；
   - 内置 **EasyTier 公益与私有节点池** 管理器：支持多行填写自定义节点与在线订阅 URL，一键 **「测速检测」** 并发探测连通性与延迟，保存后供免服房间自动随机优选。
2. **标签 2 · 一键部署向导**：
   - 支持 **Docker 单容器（推荐） / Linux 一键脚本 / Windows 自启宿主** 三种目标；
   - 只需填入服务器公网 IP/域名并点一下 **「一键随机生成密钥与令牌」**，即可实时生成免手工替换的完整部署命令，附带 3 步检查清单与 **「一键填入上方连接配置」** 快捷回填。
3. **标签 3 · 外部组网生态（傻瓜化 3 步引导添加）**：
   - 覆盖 **Tailscale（推荐） / ZeroTier / NetBird / WireGuard（纯用户态免驱）** 四大生态；
   - 实时诊断本机客户端安装、运行、登录状态与虚拟 IP；点击 **「开始引导添加」** 后按 **Step 1 → Step 2 → Step 3** 手把手带着操作（自动检测跳步、ZeroTier 输入 16 位 ID 生成加入命令、WireGuard 支持原生文件选择框直接导入 `.conf`），完成后一键开启联动并在「我的设备」直连。

![节点与部署标签 1：节点连接与 EasyTier 公益/私有节点池](images/07-nodes-deploy.png)

![节点与部署标签 2：交互式一键部署向导](images/13-deploy-wizard.png)

![节点与部署标签 3：外部组网生态 3 步傻瓜化添加向导](images/14-mesh-ecosystem-wizard.png)

---

### 3.10 偏好设置、托盘与外部组网联动

进入左侧 **「偏好设置」** 页面可以微调客户端行为：

- **窗口样式预览**：实时切换右上角无边框窗体按钮风格（**Windows 11** / **Linux GNOME**）；
- **系统托盘与高对比度带底色图标**：桌面端程序图标、任务栏、Alt+Tab、系统托盘与 Linux 启动器均采用**曜石圆角底板 + 纯白/天蓝双棱**高对比度图标，在浅色与深色壁纸/任务栏下均可清晰辨识；
- **外部组网生态联动**：开关控制 Tailscale / ZeroTier / NetBird / WireGuard，并支持在 **WireGuard 配置导入** 区域直接粘贴或导入标准 `.conf` 隧道配置；
- **硬件编解码与画质默认项**：配置优先硬件编解码（100ms 探针超时自动静默降级至软编防黑屏）、默认 YUV 4:4:4 与自动挂载 VDD。

![偏好设置页：窗口风格、16px 托盘预览、外部组网与编解码选项](images/08-settings.png)

> **Windows 10 实机桌面图标效果（带曜石圆角底色的 `Miryn.exe` 位于左侧 Microsoft Edge 下方）**：

![Windows 10 虚拟机桌面上的高对比度带底色 Miryn 图标](images/10-win10-vm-icon.png)

---

## 4. 服务端与被控端部署指南

### 4.1 方式一：Docker 单容器部署服务端（推荐）

```bash
# 1. 在项目根目录构建镜像（可选 --build-arg INSTALL_EASYTIER=true 内置 EasyTier 协调器）
docker build -f deploy/Dockerfile -t miryn-node:latest .

# 2. 启动单容器私有节点（控制面 8787/tcp + QUIC 中继 14433/udp + 内置 SQLite）
docker run -d --name miryn-node --restart=always \
  -p 8787:8787/tcp \
  -p 14433:14433/udp \
  -p 11010:11010/tcp \
  -p 11010:11010/udp \
  -v /opt/miryn:/data \
  -e MIRYN_DB_URL="sqlite:///data/miryn.db?mode=rwc" \
  -e MIRYN_NODE_NAME="miryn-primary" \
  -e MIRYN_SECRET="<替换为高强度随机密钥>" \
  -e MIRYN_API_TOKEN="<替换为控制面Bearer令牌>" \
  -e MIRYN_PUBLIC_QUIC_ADDR="<你的公网IP>:14433" \
  -e MIRYN_CONTROL_URL="http://<你的公网IP>:8787" \
  miryn-node:latest
```

也可以直接使用 [deploy/docker-compose.yml](file:///E:/脚本编写存放/git/Miryn/deploy/docker-compose.yml)：

```bash
MIRYN_SECRET="<强随机密钥>" \
MIRYN_PUBLIC_QUIC_ADDR="<公网IP>:14433" \
docker compose -f deploy/docker-compose.yml up -d
```

### 4.2 方式二：Linux 单二进制 + systemd 部署服务端

在 Debian / Ubuntu 等任意 Linux x86_64/arm64 主机上（无需安装 PostgreSQL/Redis）：

```bash
# 编译或拷贝 release 产物 target/release/miryn-server
sudo ./deploy/install-linux.sh --mode server --bin ./miryn-server

# 编辑自动生成的配置文件（补充公网 IP 与 MIRYN_API_TOKEN）
sudo nano /etc/miryn/server.env
sudo systemctl restart miryn-server.service

# 验证健康检查
curl http://127.0.0.1:8787/health
```

### 4.3 部署 Linux 无人值守被控端（`miryn-host`）

适用于有桌面的 Linux（X11 / Wayland）以及纯命令行服务器（Headless，自动提供内置 SSH）：

```bash
# 推荐在 X11 桌面主机安装抓屏、输入与剪贴板依赖
sudo apt-get install -y ffmpeg xdotool xclip

# 准备环境变量 /etc/miryn/host.env
sudo mkdir -p /etc/miryn /var/lib/miryn-host
sudo tee /etc/miryn/host.env >/dev/null <<'EOF'
MIRYN_SERVER_URL=http://<你的公网IP>:8787
MIRYN_API_TOKEN=<与服务端一致的API令牌>
MIRYN_ACCESS_KEY=<与桌面端一致的设备访问密钥>
MIRYN_DEVICE_NAME=My-Linux-Desktop
MIRYN_QUIC_BIND=0.0.0.0:14434
MIRYN_DISPLAY=:0
MIRYN_XAUTHORITY=/var/run/lightdm/root/:0
MIRYN_CAPTURE_WIDTH=1280
MIRYN_CAPTURE_HEIGHT=720
MIRYN_CAPTURE_FPS=24
MIRYN_RECV_DIR=/tmp/miryn-received
EOF
sudo chmod 600 /etc/miryn/host.env
```

随后注册 systemd 守护进程即可开机自启，自动向服务端注册在线并上报 TLS 证书指纹。

### 4.4 Windows 便携版打包与 SYSTEM 穿透服务

```powershell
# 生成免驱动绿色便携版 dist\windows\Miryn-portable.exe（零权限即点即用）
.\deploy\windows\build-portable.ps1

# 如需同时生成 MSI / NSIS 安装包
.\deploy\windows\build-portable.ps1 -IncludeInstaller

# （可选，需管理员 PowerShell）注册 LocalSystem 服务以支持无人值守穿透 UAC 与锁屏
.\deploy\windows\install-service.ps1 -BinaryPath "C:\Program Files\Miryn\Miryn.exe"
```

---

## 5. 快捷键、环境变量与安全加固速查

### 5.1 常用快捷键

| 快捷键 | 作用范围 | 功能 |
| :--- | :--- | :--- |
| `Ctrl + K` | 全局（非键盘锁定态） | 打开 / 关闭快速连接与设备搜索指令面板 |
| `↑` / `↓` / `Enter` | 指令面板 | 选择设备或直接确认 9 位设备码连接 |
| `Esc` | 全局（非键盘锁定态） | 关闭弹窗、右侧网络抽屉或文件快传浮窗 |
| 悬浮条 **键盘锁定** | 远程桌面会话 | 开启后将 `Ctrl+K`、`Esc` 等组合键直接透传给远端主机 |

### 5.2 核心环境变量速查

| 组件 | 变量名 | 默认值 | 说明 |
| :--- | :--- | :--- | :--- |
| `miryn-server` | `MIRYN_HTTP_BIND` | `0.0.0.0:8787` | HTTP 控制面与信令监听地址 |
| `miryn-server` | `MIRYN_QUIC_BIND` | `0.0.0.0:8788`（容器 `14433`） | QUIC 中继 UDP 监听地址 |
| `miryn-server` | `MIRYN_DB_URL` | `sqlite://miryn-server.db?mode=rwc` | 内置 SQLite 数据库路径 |
| `miryn-server` | `MIRYN_SECRET` | — | HMAC 票据与中继签名密钥（生产必填） |
| `miryn-server` | `MIRYN_API_TOKEN` | 无（开放模式） | 开启后所有 `/api/v1/*` 接口强制 Bearer 鉴权 |
| `miryn-server` | `MIRYN_PUBLIC_QUIC_ADDR` | `127.0.0.1:8788` | 下发给客户端的公网 QUIC 中继可达地址 |
| `miryn-host` | `MIRYN_SERVER_URL` | `http://127.0.0.1:8787` | 控制面地址 |
| `miryn-host` | `MIRYN_ACCESS_KEY` | **必填** | 与主控端共享的端到端连接认证密钥 |
| `miryn-host` | `MIRYN_API_TOKEN` | 无 | 对应服务端 `MIRYN_API_TOKEN` |
| `miryn-host` | `MIRYN_CAPTURE_FPS` | `24` | 采集帧率（`1..=60`） |
| `miryn-desktop` | `MIRYN_SERVER_URL` / `MIRYN_ACCESS_KEY` / `MIRYN_API_TOKEN` | 读取图形化配置 | 环境变量存在时优先覆盖本地持久化配置 |

### 5.3 生产环境安全加固建议

1. **务必配置高强度密钥**：在公网部署 `miryn-server` 时同时设置随机 `MIRYN_SECRET` 与 `MIRYN_API_TOKEN`，避免控制面被匿名枚举。
2. **启用 HTTPS 反向代理**：生产公网环境建议在 `miryn-server` `8787/tcp` 前挂载 Nginx / Caddy 自动签发 HTTPS 证书，保护控制面 HTTP Bearer Token。
3. **仅放行必要端口**：云主机安全组仅需放行控制面端口（`8787/tcp` 或反代 `443/tcp`）、QUIC 中继端口（`14433/udp`），以及按需放行 EasyTier 协调端口（`11010/tcp+udp`）。
4. **证书指纹 Pinning**：直连模式下客户端会自动比对服务端登记的主机 TLS 证书 SHA-256 指纹，无需手动关闭安全校验即可防范局域网中间人劫持。

---

## 6. 常见问题排查（FAQ）

| 现象 | 常见原因 | 排查与解决方法 |
| :--- | :--- | :--- |
| 连接节点报错 `401 Unauthorized` | 服务端启用了 `MIRYN_API_TOKEN`，客户端未填或填错 | 在桌面端「节点与部署」填写与服务端一致的 **服务端 API 令牌** 后重新测试保存 |
| 点击远程桌面提示认证失败 | 桌面端与被控端 `MIRYN_ACCESS_KEY` 不一致 | 核对桌面端输入的 **设备访问密钥** 与被控端 `/etc/miryn/host.env` 中的 `MIRYN_ACCESS_KEY` |
| Linux 被控端画面显示彩色测试条（Mock） | `DISPLAY` 或 `XAUTHORITY` 未指向当前登录桌面，或未安装 `ffmpeg` | 在 Linux 上执行 `ps -ef \| grep Xorg` 确认 `-auth` 路径（如 `/var/run/lightdm/root/:0`）并写入 `MIRYN_XAUTHORITY`，确认已安装 `ffmpeg` |
| Linux 远控无法点击鼠标或输入按键 | 未安装 `xdotool` 或无 X11 权限 | 安装 `xdotool` 并确认 `MIRYN_XAUTHORITY` 正确；Wayland 环境请确保授权 portal 或切换至 X11/内置 SSH |
| 公网中继一直超时 | 云服务器安全组未放行 UDP `14433` 或 `MIRYN_PUBLIC_QUIC_ADDR` 写成了内网 IP | 检查云安全组放行 `14433/UDP`，并确保服务端 `MIRYN_PUBLIC_QUIC_ADDR` 填写公网 IP（如 `8.133.212.142:14433`） |
| Windows 资源管理器里旧 exe 仍显示旧图标 | Windows 图标缓存未刷新 | 执行 `ie4uinit.exe -show` 或重启 `explorer.exe`，最新构建的 `miryn-desktop.exe` 已内置完整带底色多尺寸 `icon.ico` |
| 虚拟机（如 QEMU `-vga std`）抓屏回落 Mock | 虚拟机使用 Microsoft Basic Display Driver，不支持 DXGI 桌面复制 | 属正常静默降级保护，SSH 终端与文件快传不受影响；切换支持 WDDM 驱动的显卡或在物理机运行即可启用真实 DXGI 抓屏 |
