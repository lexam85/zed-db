# Zed fork builds

**Unofficial build.** This is a modified version of [Zed](https://github.com/zed-industries/zed),
made independently. It is not affiliated with, endorsed by or supported by Zed Industries.
Please report problems here, not to the Zed project.

## What's changed

The code is on the [`my-panels`](../../tree/my-panels) branch: the latest stable Zed release plus
its own commits, listed in [its history](../../commits/my-panels):

- a database panel (MySQL, PostgreSQL, SQLite, MongoDB, SSH tunnels) with schema-aware
  completion and query checks in SQL files and SQL strings of code;
- quick fixes that install missing Python and npm packages;
- side panel buttons with drag and drop, and stacked dock panels;
- update checks for these builds.

## Download

This branch only holds the macOS build: `.github/workflows/macos.yml` builds Zed for Macs with
Apple Silicon (macOS 12 or newer) every Monday when `my-panels` or the Zed release changed, and
publishes it under [Releases](../../releases). Run it by hand from the Actions tab.

Download `Zed-aarch64.dmg` from the latest release and drag Zed to Applications. The app isn't
notarized, so on the first launch right-click it and choose Open. After that the editor checks for
new builds itself.

## License

Zed is licensed under GPL-3.0-or-later, with some components under Apache-2.0; this fork keeps
those licenses. The complete source of every build is the `my-panels` branch, which includes
`LICENSE-GPL` and `LICENSE-APACHE`. "Zed" and its logo belong to Zed Industries.
