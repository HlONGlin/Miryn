# Miryn 本地开发与打包强制规范

## 1. Android 手机版强制签名规范（必须遵守）

- **所有 Miryn Android APK 打包与正式签名，必须使用 Frostmark 生成的本机签名目录**：
  - 签名目录：`E:\bulid\Miryn-signing-20261207`
  - 签名配置文件：`E:\bulid\Miryn-signing-20261207\signing.local.properties`
  - 密钥库文件：`E:\bulid\Miryn-signing-20261207\release-key.jks`
- **禁止事项**：
  - 严禁重新生成临时 keystore 或替换已有签名密钥（否则已安装手机无法覆盖升级）。
  - 严禁将 `E:\bulid\Miryn-signing-20261207` 中的密码、私钥或 `signing.local.properties` 提交进 Git 仓库或打印到终端/日志中。
  - 默认打包必须走 `scripts/build-android.ps1` 的正式签名 release 流程，脚本已默认绑定 `E:\bulid\Miryn-signing-20261207`，若该目录缺失必须直接报错中止。

## 2. 推荐打包命令

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\build-android.ps1
```

产物输出：`dist/android/Miryn-android-arm64.apk`（ARM64-v8a，使用 `E:\bulid\Miryn-signing-20261207` 正式签名）。

## 3. 核心工程约束

- 保持 `crates/miryn-proto/` 协议层向后兼容，不破坏既有 PC/Android 互通协议。
- 零外部插件，所有能力内置；Windows 子进程严禁弹出黑框（保持 `CREATE_NO_WINDOW`）。
