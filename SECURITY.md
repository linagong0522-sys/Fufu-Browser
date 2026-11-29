# Security Policy

## Supported versions

Fufu Browser v5.x（目前主線）。舊版或自行修改的 fork 不保證支援。

## Reporting a vulnerability

請**不要**直接在公開 GitHub Issue 貼出可利用細節、Token、Cookie、帳密或本機路徑。

請透過下列其中一種方式私下回報：

1. GitHub Security Advisory（Repository → Security → Report a vulnerability）。
2. 若你已取得維護者聯絡方式，使用該私人管道。

請提供：

- 受影響版本／commit。
- 重現步驟（最小 PoC）。
- 影響範圍（本機／LAN／Cloudflare Tunnel／訪客分享）。
- 你認為的嚴重度（P0/P1/P2）與建議修法。

我們會在合理時間內確認、修正並在修復後致謝（除非你要求匿名）。

## Security model（摘要）

- 主控台預設只綁 `127.0.0.1:19888`。loopback 不是認證邊界：`auth_layer` 會檢查 `Host`、`Sec-Fetch-Site`、`Origin`，非訪客 `/api/*` POST 需要 `X-Fufu-CSRF: 1`。
- `/s/:token` 與 `/api/guest/:token/*` 是獨立訪客流程，使用 token + 房門 cookie；房主可即時收回/踢人。
- Cloudflare Tunnel 會暴露整個主控台；遠端登入通行碼存於 `fufu_remote_pass.txt`（明文）。請只在必要時開啟 tunnel。
- 每台 CDP 埠（`19200+idx`、虛擬 `19201+`）都是本機高權限介面；只綁 loopback，但任何本機程式都應視為可控制瀏覽器。
- `fufu_ext` 只注入 `http(s)` 頁面；sidebar 需有 `fufu_idx` 才顯示。已移除自動帳密收集/回填與 prototype 覆寫。
- `fufu_accounts.json` 使用 Windows DPAPI；`fufu_config.json` 的 `custom_proxy` 可能是明文。

## Out of scope

- 使用者自行把 `listen_lan` 開在不可信網路、或把 tunnel URL 公開。
- 使用者自行載入的第三方腳本／`.record`／擴充功能。
- 已取得本機同使用者權限後的任意本機程式行為（CDP 埠、DPAPI 同使用者解密）。
- 遊戲服務本身的 ToS／帳號處分。

## Hardening checklist for users

- 不要提交 `fufu_remote_pass.txt`、`fufu_accounts.json`、`fufu_shares.json`、`fufu_config.json`。
- 不要把主控台 tunnel URL 當分享連結；分享請用 `/s/:token`。
- 只在可信任的區網開 `listen_lan`；需要跨網請用 Cloudflare Tunnel（HTTPS）。
- 定期更新 FFmpeg／cloudflared／Chrome for Testing。
