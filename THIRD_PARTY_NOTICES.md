# Third-Party Notices

Fufu Browser 的**原始碼**以 MIT License 釋出（見 `LICENSE`）。以下第三方元件**不隨本 repository 打包**，由 `scripts/setup_bins.ps1` 或使用者自行下載；它們各自受不同授權條款約束。

## FFmpeg

- 來源：`https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip`
- 典型授權：**GPLv3**（essentials build 含 libx264 等 GPL 元件）。
- 本 repo 不含 `bin/ffmpeg.exe`。若你要散布包含 FFmpeg 的 binary release，必須遵守 GPLv3：提供對應源碼、授權文字與必要通知。
- FFmpeg 是獨立行程（本專案以 `Command` 啟動），不是 link 進 Rust binary。

## cloudflared

- 來源：`https://github.com/cloudflare/cloudflared`
- 授權：**Apache License 2.0**。
- 散布時請保留其 `LICENSE`／`NOTICE`。

## Chrome for Testing

- 來源：`https://googlechromelabs.github.io/chrome-for-testing/`
- 授權：受 Google Chrome 條款約束；不是可自由再散布的 BSD Chromium。
- 本專案只在使用者本機下載並以 `--app` 啟動；請自行確認你的散布方式符合 Google 條款。

## Rust crates

`Cargo.lock` 內主要為 MIT／Apache-2.0／BSD 授權（例如 `tokio`、`axum`、`tungstenite`、`windows-sys`、`sha1`、`base64`）。若你要製作 binary release，建議執行 `cargo deny` 或 `cargo about` 產生完整授權清單。

## 商標

`Cloudflare`、`Chrome`、`Chromium`、`Edge`、`OSLink` 等為其各自權利人的商標。本專案非上述公司官方產品，名稱中的「OSLink-style」僅為描述性比較。
