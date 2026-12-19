# Miryn 1.3.1 Windows 服务版

## 通过 Miryn 公网中继与设备码直接控制登录界面（不依赖 Windows 远程桌面）

安装 Miryn Windows 服务版后，系统服务 `MirynService` 在 Windows 开机阶段即自动启动，无需开启或依赖 Windows 自带远程桌面（RDP / `mstsc.exe`）：

1. **首次配置**：安装完成后从开始菜单打开 Miryn，配置公网中继节点（或局域网/虚拟组网），开启「允许被控」，并设置**固定访问密码**（用于开机未登录与锁屏下的无人值守验证）。
2. **自动同步本机设备码与证书**：桌面端会自动将本机 9 位设备码、QUIC 证书指纹、中继地址和固定密码通过本地受保护命名管道同步给 `MirynService`（加密/受保护保存在 `%ProgramData%\Miryn\service-host`，仅 `SYSTEM` 与管理员可读）。
3. **开机未登录 / 锁屏 / UAC 直控**：
   - 重启电脑停留在 Windows 登录界面，或执行 `Win+L` 锁屏后，Windows/Linux/Android 控制端只需在主界面输入 **9 位设备码 + 固定访问密码**，即可经由 Miryn 公网中继（QUIC/UDP 中继与 TCP/WebSocket 中继自动兜底）直接看到并操作 Windows 登录界面。
   - 远端桌面顶部工具栏及宏键盘提供一键 **Ctrl+Alt+Del**，由 Session 0 系统服务调用 Windows `SendSAS` 唤醒登录密码框。
   - 输入 Windows 账户密码登录后，会话主机线程自动从 `WinSta0\Winlogon` 无缝切换到 `WinSta0\Default`，远程连接不中断，且后续 UAC 管理员提权弹窗同样可直接操作。

## 架构说明

- **Session 0 守护服务 (`MirynService.exe`)**：以 `LocalSystem` 运行，监听 Windows 会话切换事件（登录、注销、锁屏、解锁、快速用户切换），维护受保护的配置目录与 `\\.\pipe\MirynServiceControl` 本地控制通道，并负责响应 `SendSAS`（Ctrl+Alt+Del）。
- **活动控制台会话主机 (`MirynService.exe --session-host`)**：由 Session 0 服务以 `LocalSystem` 令牌派生到当前活动控制台会话（Session 1+），内置 `miryn-host` 引擎（DXGI + GDI 兜底采集、Media Foundation H.264 编码、动态桌面切换的键鼠输入注入），并与桌面端共享单一设备码与监听端口，避免重复注册冲突。
- **桌面端界面 (`Miryn.exe`)**：检测到 `MirynService` 运行时自动托管给系统服务，不再启动重复的内置被控实例；未安装系统服务的便携版仍保留内置被控模式。

## 构建、升级与卸载

- 使用 `scripts/build-windows-service.ps1` 构建 x64 安装包（纯 Rust + NSIS，无需 `.NET Framework` 编译器）。
- 支持从 `1.3.0` / `1.3.1` 原位升级，安装程序会自动将旧版 `LocalService` 升级配置为 `LocalSystem` 并启用 `SoftwareSASGeneration` 策略。
- 卸载前建议从托盘退出 Miryn，再在 Windows「已安装的应用」中卸载 `Miryn Desktop and Service`（保留用户数据目录）。
