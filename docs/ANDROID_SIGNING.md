# Miryn Android 签名配置说明

Miryn Android 手机版使用 **Frostmark**（`E:\脚本编写存放\git\Frostmark`）生成的正式签名 Profile：

- **固定签名目录（仓库外）**：`E:\bulid\Miryn-signing-20261207`
- **配置文件**：`E:\bulid\Miryn-signing-20261207\signing.local.properties`
- **私钥库**：`E:\bulid\Miryn-signing-20261207\release-key.jks`

## 构建正式签名 APK

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\build-android.ps1
```

`scripts/build-android.ps1` 会自动读取 `E:\bulid\Miryn-signing-20261207\signing.local.properties` 并在构建完成后清除进程环境变量，最终输出已签名的 `dist/android/Miryn-android-arm64.apk`。

> **安全提醒**：请妥善备份 `E:\bulid\Miryn-signing-20261207` 目录，切勿提交到任何 Git 仓库。
