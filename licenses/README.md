# Licences

- `LICENSE`, at the root of the repository, is the MIT licence of ShrinkPub's own
  code.
- `LICENCES.txt` says which licence applies to what and where the source code is.
  It is written for the person who installs a package.
- `libimagequant-COPYRIGHT` is the `COPYRIGHT` file of the Rust crate `imagequant`,
  unchanged. It holds the copyright notices of libimagequant and the complete text
  of the GNU General Public License, version 3.

## Why they are shipped

The engine links `imagequant`, which is under GPL-3.0-or-later. A program that
contains it is given as a whole under the same licence, and that licence asks for
its text, the copyright notices and a way to the source code to travel with the
program.

`bundle.resources` in `src-tauri/tauri.conf.json` puts `LICENSE` and the two
other files into every package, in a `licenses` folder next to the program. The
`License` tag of the rpm and the `<project_license>` of the Flatpak metadata name
both licences.

When `imagequant` is updated, copy its `COPYRIGHT` file over
`libimagequant-COPYRIGHT` again. The file is in the crate's folder in cargo's
registry cache.

## What is not here yet

- The copyright notices and licence texts of the other Rust crates in `Cargo.lock`
  and of the npm packages that end up in the window. MIT, Apache-2.0, BSD, Zlib,
  ISC and MPL-2.0 all ask for their notice to travel with the program.
- A `copyright` file for the Debian package (`/usr/share/doc/<package>/copyright`).
- The notices of the system libraries that the AppImage takes from the build
  runner.
