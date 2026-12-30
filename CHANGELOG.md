# Changelog

## Unreleased

- The notice about a new version is a line in the footer. Before, it was a card
  over the list that covered controls in a small window.
- Settings has a checkbox to turn the check for updates off. A check gives up
  after 15 seconds, and a pre-release version is told about the release.
- The packages carry the licence texts and say where the source code is. The rpm
  and the Flatpak name both licences, MIT and GPL-3.0-or-later.
- The Linux packages describe the program and file it under Utilities.
- The content security policy of the window no longer lists the development
  server.
- The README says how to open the unsigned packages on macOS and Windows.

## 2.0.0 - 2026-12-28

- Rebuilt as a Tauri 2 app with a Rust engine and a command line tool. It
  replaces the Electron app.
- Each book has its own quality setting, and the Settings panel holds the
  default.
- Packages for macOS, Windows and Linux: `.deb`, `.rpm`, Flatpak and AppImage.

Earlier history lives in the commit log.
