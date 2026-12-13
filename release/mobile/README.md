# FayGer Mobile Pocket Guardian (`release/mobile/`, `v0.3.2`) / 移动端随身监护套件

**FayGer Pocket Guardian** (`v0.3.2`) empowers the **Human Prime** (`人类原型`) to supervise mounted `iFay` / `coFay` souls, toggle explicit **Faying** mandates, one-tap **`HIDE` / `SEVER`** online `chn_` channel facets across third-party platforms, approve or reject high-risk **CAP** capability requests, inspect **FayID** & **GMChain** (`公誉链`) / **MeriToken** (`美誉值`, `μ`) standing, monitor `FHBP/1.0` embodied hardware **Host** (`宿主`) telemetry, and press the **Red `G0` Emergency Brake** from any smartphone on the local network.

---

## Delivery Matrix (Android & iOS) / 双端获取与构建矩阵

| Platform / 平台 | Zero-Install Today / 即开即用 | Native App Package / 原生安装包与工程 |
| :--- | :--- | :--- |
| **Android (8.0+ / API 26+)** | Open `http://<HOST-LAN-IP>:7979/mobile` in Chrome → **Add to Home Screen** | Direct downloadable **`fayger-mobile-guardian-android.apk`** (`~17 KB` zero-AndroidX pure Android SDK `Activity` + `WebView` wrapper, debug-signed for direct sideloading and verifiable via `apksigner verify --print-certs`), built from [`./android/`](./android/app/build.gradle) |
| **iOS (iPhone & iPad)** | Open `http://<HOST-LAN-IP>:7979/mobile` in Safari → **Share → Add to Home Screen** | **iOS TestFlight Engineering Kit** (supports up to Apple's 10,000-tester platform cap once an Apple Developer Team ID is configured; **no public TestFlight link is active yet** — use Mobile Guardian PWA at `http://<LAN-IP>:7979/mobile` today) via [`./ios-testflight/`](./ios-testflight/README.md) |

---

## 1. Android Native Companion (`fayger-mobile-guardian-android.apk`)

### Download Prebuilt APK

Download **`fayger-mobile-guardian-android.apk`** (and verify `fayger-mobile-guardian-android.apk.sha256`) directly from the [GitHub Releases](https://github.com/ChainMode/FayGer/releases) page and install on any Android 8.0+ (`minSdk 26`) phone or tablet. Because the app is a zero-AndroidX pure Android SDK `Activity` + `WebView` wrapper (`~17 KB`), it is compact, debug-signed for direct sideloading, and verifiable via `apksigner verify --print-certs`:

```bash
adb install -r fayger-mobile-guardian-android.apk
```

### Build from Source (`release/mobile/android/`)

The Android project in [`./android/`](./android/settings.gradle) uses pure Android SDK classes (`android.app.Activity` + `android.webkit.WebView`, `compileSdk 34`, **zero AndroidX or Node.js dependencies**) so CI and local builds finish in ~15 seconds:

- Manifest (`INTERNET` + `usesCleartextTraffic="true"` for LAN `FayGer` pairing): [`android/app/src/main/AndroidManifest.xml`](./android/app/src/main/AndroidManifest.xml)
- Native WebView + `SharedPreferences` pairing shell: [`android/app/src/main/java/ai/ifay/fayger/MainActivity.java`](./android/app/src/main/java/ai/ifay/fayger/MainActivity.java)
- Bundled offline preview + LAN pairing console: [`android/app/src/main/assets/index.html`](./android/app/src/main/assets/index.html)

```bash
cd release/mobile/android
gradle assembleDebug
# Output: app/build/outputs/apk/debug/app-debug.apk
```

---

## 2. iOS PWA & TestFlight Pipeline (`release/mobile/ios-testflight/`)

- **Today (Zero Cost)**: Visit `http://<HOST-LAN-IP>:7979/mobile` in mobile Safari and tap **Share → Add to Home Screen** for full-screen `/mobile` Pocket Guardian supervision.
- **iOS TestFlight Engineering Kit**: Supports up to Apple's 10,000-tester platform cap once an Apple Developer Team ID is configured (**no public TestFlight link is active yet** — use Mobile Guardian PWA at `http://<LAN-IP>:7979/mobile` today). Maintainers with an Apple Developer Team ID can follow [`ios-testflight/README.md`](./ios-testflight/README.md) and run [`ios-testflight/build-testflight.sh`](./ios-testflight/build-testflight.sh).
