# ShrinkPub

> [!IMPORTANT]
> LLM disclosure: This codebase was written with substantial help from large language models: AI coding agents working from the [`AGENTS.md`](AGENTS.md) brief in this repo.

ShrinkPub is a Tauri desktop app that makes EPUB files smaller: drop your books
into the window, pick a quality tier, and each one gets a recompressed
`Book (shrunk).epub` sibling. Originals are never modified, images are only
replaced when the recompressed version is actually smaller, and nothing is ever
left behind on disk — the whole book is repacked in memory.

**Latest release:** v<!-- version -->2.0.0<!-- /version --> · [Download](https://github.com/L-K-M/ShrinkPub/releases/latest)

![Screenshot of ShrinkPub showing dropped EPUB files with their compression results and the quality selector](./media-sources/screenshot.png)

> [!IMPORTANT]
> LLM Disclosure: This project was developed with the assistance of large language models (AI coding tools).

## Installation

The [latest release](https://github.com/L-K-M/ShrinkPub/releases/latest) has packages for macOS,
Windows and Linux (x86_64):

- Debian, Ubuntu: `sudo apt install ./ShrinkPub_<version>_amd64.deb`
- Fedora: `sudo dnf install ./ShrinkPub-<version>-1.x86_64.rpm`
- openSUSE: `sudo zypper install --allow-unsigned-rpm ./ShrinkPub-<version>-1.x86_64.rpm`
- Flatpak: `flatpak install ./ShrinkPub-<version>-linux.flatpak`. It uses the GNOME runtime from
  [Flathub](https://flathub.org/setup) and can read and write your home folder.
- AppImage: make the file executable and run it. On Ubuntu 22.04 and later it
  needs `libfuse2` (`sudo apt install libfuse2`).

### Opening it the first time

The packages are built without a signing certificate, so macOS and Windows hold
them back the first time. That is not a sign of a broken file.

- **macOS** refuses to open ShrinkPub and calls it damaged or unverified. Either
  choose "Open Anyway" under System Settings, Privacy & Security, or remove the
  quarantine mark in Terminal:
  `xattr -dr com.apple.quarantine /Applications/ShrinkPub.app`.
- **Windows** says that SmartScreen protected your PC. Choose "More info" and
  then "Run anyway".

What changed between versions is in the [CHANGELOG](./CHANGELOG.md).

To build it yourself:

```bash
# Clone the repository
git clone https://github.com/L-K-M/ShrinkPub.git
cd ShrinkPub

# Install dependencies
npm install

# Run in development mode
npm run tauri dev

# Build for production
npm run tauri build
```

The built bundles land in `src-tauri/target/release/bundle/`.

## Command line

The same engine ships as a CLI for batch use:

```bash
cargo run -p shrinkpub-cli -- --quality low Book1.epub Book2.epub
```

## How it shrinks

EPUBs are zip containers whose weight is almost entirely JPEG/PNG payload.
ShrinkPub re-encodes JPEGs at the tier's quality, palette-quantizes PNGs, and
downscales oversized images at the lower tiers — then keeps whichever version
is smaller, byte for byte. Everything else in the book is copied through
untouched, and the output container is OCF-compliant (`mimetype` first, stored)
even when the source wasn't. See [MODERNIZATION.md](./MODERNIZATION.md) for the
full design (and the audit of the Electron app this replaced).
