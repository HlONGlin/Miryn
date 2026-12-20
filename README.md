<div align="center">

<img src="docs/images/readme/hero-prism.svg" alt="Miryn — 零驱动多链路智能远程桌面与跨端双向互控平台" width="100%" />

<br />

[![Version](https://img.shields.io/badge/version-v1.3.2-0EA5E9?style=flat-square&logo=rust&logoColor=white)](https://github.com/HlONGlin/Miryn/releases)
[![Platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20Linux%20%7C%20Android-6366F1?style=flat-square)](#全平台能力矩阵)
[![Transport](https://img.shields.io/badge/transport-QUIC%20TLS%201.3-10B981?style=flat-square)](#智能多链路与外部组网协同)
[![Zero Plugins](https://img.shields.io/badge/plugins-Zero%20External%20Dependencies-F472B6?style=flat-square)](#核心引擎一览)

<p>
  <a href="#界面实景预览"><b>界面实景</b></a> ·
  <a href="#智能多链路与外部组网协同"><b>智能选路</b></a> ·
  <a href="#pc--android-真正双向互控"><b>双向互控</b></a> ·
  <a href="#核心引擎一览"><b>核心引擎</b></a> ·
  <a href="#全平台能力矩阵"><b>平台矩阵</b></a> ·
  <a href="docs/MIRYN_GUIDE.md"><b>完整图文教程书</b></a> ·
  <a href="#快速构建与部署"><b>构建部署</b></a>
</p>

</div>

---

## 界面实景预览

纯净无冗余的浅色 / 曜石 OLED 深色双主题设计，桌面端精密高效、移动端单手直达：

### 🖥️ 电脑端（Windows / Linux）

<table>
  <tr>
    <td width="50%" align="center">
      <img src="docs/images/01-devices-light.png" alt="Miryn 电脑端浅色主界面" width="100%" /><br />
      <sub><b>浅色主界面</b> · 精密设备列表与智能快连</sub>
    </td>
    <td width="50%" align="center">
      <img src="docs/images/02-devices-dark.png" alt="Miryn 电脑端深色主界面" width="100%" /><br />
      <sub><b>曜石深色主题</b> · 夜间护眼与高对比状态胶囊</sub>
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <img src="docs/images/05-remote-desktop-hud.png" alt="Miryn 电脑端远程桌面与性能 HUD" width="100%" /><br />
      <sub><b>远程桌面会话</b> · 120 FPS / 4:4:4 锐利与实时 HUD</sub>
    </td>
    <td width="50%" align="center">
      <img src="docs/images/06-ssh-terminal.png" alt="Miryn 电脑端内置 SSH 终端" width="100%" /><br />
      <sub><b>内置 SSH / PTY 终端</b> · 复用加密隧道直连运维</sub>
    </td>
  </tr>
</table>

### 📱 手机端（Android · 原生拇指流）

<table>
  <tr>
    <td width="33%" align="center">
      <img src="docs/images/readme/ui-android-devices-light.png" alt="Miryn Android 浅色设备列表" width="100%" /><br />
      <sub><b>设备列表（浅色）</b> · 四标签胶囊底栏</sub>
    </td>
    <td width="33%" align="center">
      <img src="docs/images/readme/ui-android-quick-dark.png" alt="Miryn Android OLED 深色快连" width="100%" /><br />
      <sub><b>智能快连（OLED 深色）</b> · 组网与免服入口</sub>
    </td>
    <td width="33%" align="center">
      <img src="docs/images/readme/ui-android-settings-dark.png" alt="Miryn Android OLED 深色设置" width="100%" /><br />
      <sub><b>偏好与安全（OLED 深色）</b> · 快传目录与 PIN 锁屏</sub>
    </td>
  </tr>
</table>

<p align="center">
  <img src="docs/images/readme/ui-android-remote-landscape.png" alt="Miryn Android 横屏沉浸全屏远程桌面" width="88%" /><br />
  <sub><b>Android 横屏沉浸全屏远控</b> · 顶部折叠状态胶囊 + 贴边拖拽悬浮球 + 双指 0.5×–4× 缩放</sub>
</p>

<details>
<summary><b>展开更多界面：外部组网生态 &amp; 一键部署向导</b></summary>
<br />
<table>
  <tr>
    <td width="50%" align="center">
      <img src="docs/images/14-mesh-ecosystem-wizard.png" alt="Miryn 外部组网生态" width="100%" /><br />
      <sub><b>外部组网生态</b> · Tailscale / ZeroTier / NetBird / WireGuard</sub>
    </td>
    <td width="50%" align="center">
      <img src="docs/images/13-deploy-wizard.png" alt="Miryn 一键部署向导" width="100%" /><br />
      <sub><b>一键部署向导</b> · Docker 单容器与自建中继自动回填</sub>
    </td>
  </tr>
</table>
</details>

---

## 为什么选择 Miryn？

Miryn 是基于 **Rust + Tauri v2 + QUIC 多流复用** 构建的新一代远程桌面与跨端协作平台。它不需要安装任何第三方插件或虚拟网卡驱动，单文件即可运行，并在网络选路、高刷画质、移动端双向互控与安全隔离上做了深度工程化设计：

- **真正零驱动、零外挂**：桌面端单便携可执行文件开箱即用，Windows 子进程全链路静默无黑框，支持开机静默自启驻留托盘与一键检查更新。
- **6 路径智能自愈选路**：自动记忆每台设备最多 6 条历史可达路径；局域网、Mesh、IPv6 与公网候选并行错峰竞速直连，换网后自动无缝切换至 Tailscale / ZeroTier 虚拟直连、免服房间或自建中继。
- **不仅手机控电脑，电脑也能反控手机**：Android 端兼具沉浸全屏远控（触控板/直触、0.5×–4× 双指缩放、粘滞 PC 快捷键）与免 Root 被控（`MediaProjection` 录屏 + 无障碍触控注入）。
- **阅后即焚临时打洞**：除了可重启自动恢复的固定免服房间与固定 `iroh` 节点，还提供「随机打洞」模式——本次身份不落盘、会话结束即销毁，适合临时远程协助。

---

## 智能多链路与外部组网协同

<img src="docs/images/readme/smart-routing.svg" alt="Miryn 智能多链路选路与 Tailscale / ZeroTier 外部组网协同" width="100%" />

| 链路层级 | 适用场景 | 独特优势 |
| :--- | :--- | :--- |
| **局域网自动发现** | 同 Wi-Fi / 同内网 | UDP `14436` 零配置秒级发现，自动学习被控电脑 MAC 地址供 **WoL 远程唤醒** |
| **Tailscale / ZeroTier 联动** | 已有虚拟组网 | 自动探测 PC 与 Android 的虚拟网卡与在线节点，一键联动发现或复制 `虚拟IP:14435` 直连 |
| **免服跨网房间** | 无公网服务器 | 内置 **EasyTier 节点池优选** 与 **iroh P2P**（支持固定复用与「阅后即焚」随机打洞双模式） |
| **自建 QUIC 中继** | 团队/多设备专属 | 一键生成 Docker 单容器命令，9 位设备码与跨服分享码通用，支持持久 TLS 证书指纹核对 |

---

## PC ↔ Android 真正双向互控

<img src="docs/images/readme/mobile-bidirectional.svg" alt="Miryn Android 与 PC 双向互控动态展示" width="100%" />

<table>
  <tr>
    <td width="50%" valign="top">
      <h4>📱 Android 控电脑 · 原生拇指流</h4>
      <ul>
        <li><b>双模触控</b>：惯性加速触控板 + 精准直触一键切换，双指惯性滚动</li>
        <li><b>0.5×–4× 双指缩放</b>：小屏看代码、点细小按钮轻松自如</li>
        <li><b>横屏沉浸全屏</b>：隐藏系统栏与刘海适配，可折叠顶部状态胶囊 + 贴边悬浮球</li>
        <li><b>粘滞 PC 快捷键条</b>：单手点亮 <code>Ctrl</code> / <code>Alt</code> / <code>Shift</code> / <code>Win</code> 组合发键</li>
      </ul>
    </td>
    <td width="50%" valign="top">
      <h4>🖥️ 电脑反控 Android · 免 Root</h4>
      <ul>
        <li><b>原生录屏 + 无障碍注入</b>：在手机「被控」页授权后即可实时投屏、点击、滑动与系统导航</li>
        <li><b>局域网唤醒（WoL）</b>：自动记住电脑 MAC，出门前手机一键唤醒休眠主机</li>
        <li><b>双向文件快传</b>：默认直存 <code>Downloads/Miryn</code>，支持自定义接收目录与远端文件浏览下载</li>
        <li><b>OLED 深色主题</b>：浅色 / 纯黑 OLED 深色一键切换，夜间远控更省电护眼</li>
      </ul>
    </td>
  </tr>
</table>

---

## 核心引擎一览

<img src="docs/images/readme/engine-hud.svg" alt="Miryn 核心媒体、虚拟屏、开发者工具箱与零信任安全引擎" width="100%" />

- **高刷、动态码率与动态远端光标**：Windows DXGI 1ms 高精度事件驱动采集，最高 **120 FPS** + **4:4:4 锐利模式** + **2×2 双线性缩放**；支持 H.264 运行期动态码率控制（AIMD 拥塞自适应）、WebCodecs 过载关键帧自愈与解码失败自动回退 JPEG；内置 **ToDesk 风格独立远控窗口**、可切换的**顶部胶囊 / 贴边拖拽悬浮控制圆球**、精准分层性能 HUD，以及 **动态远端鼠标光标同步**（支持全部标准系统光标与自定义应用 PNG 光标实时切换）。
- **低带宽音频、无黑屏剪贴板与多文件队列**：内置音频静音抑制（DTX，空闲 0 流量发包）；原生 Win32 剪贴板同步支持窗口聚焦与 `Ctrl+V` 粘贴前即时推送，避免切换复制引发的短暂黑屏重建；桌面端支持多选与批量拖放文件队列（逐项进度、在途取消、失败重试、锁屏自动清空）。
- **超级屏 VDD 与无线副屏**：支持物理分辨率 / 1080P / 2K / 4K / 5K 超宽及自适应虚拟屏，另提供隐私黑屏、远端声音/麦克风透传与桌面 PiP 悬浮小窗。
- **内置开发者工具箱**：无需安装额外客户端，复用同一加密隧道即可使用 **内置 SSH/PTY 终端**、**TCP 端口转发**、**本地 SOCKS5 代理** 与自定义宏键盘。
- **Windows 登录界面直控与零信任安全**：首次连接核对持久 TLS 证书指纹，支持固定/临时密码、弹窗审批、只读观看、**被控端细粒度能力策略（`MIRYN_ALLOW_*`）** 与 **Argon2id PIN 锁屏**；安装版内置纯 Rust `MirynService` 系统服务（`LocalSystem`），无需依赖 Windows 远程桌面（RDP），直接通过公网中继与 9 位设备码即可控制 **Windows 登录界面、锁屏、UAC 安全桌面** 并支持工具栏一键发送 `Ctrl+Alt+Del`（`SendSAS`）。
- **生产级自建中继观测**：自建节点提供 `/health` 存活与 `/ready` 数据库就绪探针、鉴权流量统计 `/api/v1/relay/stats`、过期中继记录自动分批清理及可选持久中继 TLS 证书。

---

## 全平台能力矩阵

| 平台 | 作为主控端 | 作为被控端 |
| :--- | :--- | :--- |
| **Windows 10 / 11** | 远程桌面（60/120 FPS）、SSH、文件快传、PiP 小窗、WoL、开机自启 | DXGI 桌面与键鼠、多显示器、超级屏/无线副屏、音频与麦克风、文件与终端 |
| **Linux** | 远程桌面、SSH、文件快传、PiP 小窗、WoL、XDG 开机自启 | X11 / Wayland（取决于桌面环境授权）、无图形界面 Headless 终端与文件服务 |
| **Android ARM64** | 沉浸全屏远控、双触控与粘滞快捷键、SSH、文件快传、WoL、外部组网联动 | 录屏授权观看、无障碍触控与系统导航、双向文件快传 |

---

> **📖 需要一步一步的图文操作手册？**
> 请查看 [**Miryn 完整图文教程书 (`docs/MIRYN_GUIDE.md`)**](docs/MIRYN_GUIDE.md) — 共 11 章，配有清晰步骤标注图，涵盖首次直连、免服房间、Tailscale/ZeroTier 组网、自建中继、Android 双向互控与常见问题排查。

---

## 快速构建与部署

<details>
<summary><b>Windows 便携版 / 桌面端构建</b></summary>

在仓库根目录准备 Rust、Node.js、pnpm 与 Tauri 构建依赖：

```powershell
# Windows 单文件便携版（输出到 dist/windows/Miryn-portable.exe）
powershell -ExecutionPolicy Bypass -File .\deploy\windows\build-portable.ps1
```

通用桌面端构建：

```bash
pnpm --dir apps/desktop install --frozen-lockfile
pnpm --dir apps/desktop tauri build
```

</details>

<details>
<summary><b>Android ARM64 正式签名构建</b></summary>

准备 Android SDK、NDK 与 JDK，并按 [Android 正式签名规范](docs/ANDROID_SIGNING.md) 配置签名目录后运行：

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\build-android.ps1
```

产物输出：`dist/android/Miryn-android-arm64.apk`。

</details>

<details>
<summary><b>自建 QUIC 中继服务器（Docker / 单二进制）</b></summary>

在客户端 **节点与部署 → 一键部署向导** 中填写公网 IP 或域名，一键生成包含强随机密钥与 API 令牌的 Docker 命令并自动回填配置。

默认需放行 `8787/TCP`（控制面）与 `14433/UDP`（QUIC 中继）；如需启用 EasyTier 协调节点，另放行 `11010/TCP+UDP`。详细步骤见 [自建中继章节](docs/MIRYN_GUIDE.md#05-自建中继服务器)。

</details>

<details>
<summary><b>工作区测试与代码检查</b></summary>

```bash
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked
npm --prefix apps/desktop run build
```

</details>

---

<div align="center">
  <a href="docs/MIRYN_GUIDE.md">完整图文教程</a> ·
  <a href="docs/ARCHITECTURE.md">架构与模块说明</a> ·
  <a href="docs/ANDROID_SIGNING.md">Android 签名规范</a>
</div>
