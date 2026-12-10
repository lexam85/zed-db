# Zed fork builds

The code is on the `my-panels` branch: the latest stable Zed release plus its own commits
(database panel, side panel buttons and more).

This branch only holds the macOS build: `.github/workflows/macos.yml` builds Zed for Macs with
Apple Silicon every Monday (when `my-panels` or the Zed release changed) and publishes it under
[Releases](../../releases). Run it by hand from the Actions tab.

Install: download `Zed-aarch64.dmg` from the latest release and drag Zed to Applications. The app
isn't notarized, so on the first launch right-click it and choose Open. After that the editor
checks for new builds itself.
