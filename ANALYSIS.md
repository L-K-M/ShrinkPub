# ShrinkPub backlog

## 2026-12-30

All the pull requests below were open drafts on this date. The remaining sections cover unfinished work and integration checks.

### Open draft pull requests

| PR | Draft | What it addresses |
| --- | --- | --- |
| #41 | Keep colour profiles and greyscale when re-encoding | Preserve compatible ICC profiles, recognize plain sRGB, keep greyscale images one-channel, compress PNG profile chunks and keep original bytes when a profile does not fit the output |
| #42 | Pass truncated images through untouched | Detect structurally truncated JPEG and PNG inputs without rejecting valid files that contain trailing bytes |
| #43 | Harden output creation and input validation | Add atomic no-replace publishing, UTF-8-safe name truncation, DRM rejection while allowing font obfuscation, friendly invalid-input errors and bounded reads |
| #44 | Bound concurrent shrinks and add Stop and cancel | Add a two-book queue, waiting rows, Stop, per-row cancel, remove-cancels, retry, run identity guards and accessible status announcements |
| #45 | Add library workflows to the command line | Add recursive folders, output directories, dry run, bounded jobs, JSON Lines, quiet mode, skip-existing behavior, target size and deterministic output structure |
| #46 | Find EPUBs inside dropped folders | Add recursive folder discovery, folder buttons, traversal bounds, hidden-entry and symlink skipping, generated-output exclusion and unpacked-book guidance |
| #47 | Repack compressible text and keep entry metadata | Recompress text-like entries only when smaller and preserve entry timestamps and modes |
| #48 | Keep 256-colour artwork pixel-exact and skip the quantizer | Preserve exact palettes for eligible PNGs, avoid lossy quantization and keep exact output below Medium only within a 5 percent size tradeoff |
| #49 | Only re-encode when the saving is worthwhile | Keep originals unless a re-encode saves at least 5 percent and either 1 KiB or 20 percent, with an exact-palette exception still to integrate |
| #51 | Encode images in parallel with a bounded batch | Add bounded parallel image encoding with a 64 MP batch budget, deterministic output order and borrowed JPEG buffers |
| #53 | Show clear progress, results and errors | Replace archive-path progress with plain status, keep row errors in rows, add batch summary and failed-row navigation and move the update notice clear of notifications |
| #54 | Make window controls keyboard-reachable and align labels | Add Tab stops, accessible names for title-bar and trash controls and consistent label sizing |
| #56 | Bound image pixel counts and zip reads for untrusted books | Add a 64 MP image ceiling, a 256 MiB decoder budget and bounded reads that do not trust declared zip sizes |
| #57 | Open EPUBs from the file manager or command line | Queue command-line paths and macOS open events, add safe macOS associations and avoid making ShrinkPub the default Windows handler |
| #58 | Leave no copy when a book cannot get smaller | Remove a no-gain candidate, report that the book is already as small as possible and make the output path optional |
| #60 | Use a Rust JPEG encoder with optimized tables and adaptive chroma | Add optimized Huffman tables, adaptive chroma subsampling and a single interleaved baseline scan |
| #61 | Measure PNG palette quality and keep visibly worse results | Add per-tier SSIM targets and floors, adaptive palette growth and gentler dithering while retaining originals below the quality floor |
| #62 | Reuse a finished row when an unchanged book is dropped | Reuse a completed row when the source is unchanged and its output still exists, otherwise re-shrink in place |
| #63 | Show the update notice as a line in the footer | Move the update notice into a themed footer line and keep it clear of row controls |
| #64 | Add keyboard shortcuts and double-click to choose files | Add file and Settings shortcuts, row removal shortcuts, focusable rows and double-click on the empty state |
| #65 | Make the update check dependable and optional | Add a request timeout, treat a release as newer than its prerelease and allow the startup check to be disabled |
| #66 | Fit EPUBs under a target size | Try stronger quality tiers until the book fits a requested size or explain why it cannot fit. Show progress for each measurement and the final write |
| #67 | Describe the packages for the people who install them | Add package descriptions, category, homepage and copyright metadata |
| #68 | Tell macOS and Windows users how to open the app | Document how to open the unsigned packages |
| #69 | Correct the developer documentation | Correct build, command-line and architecture documentation |
| #70 | Ship the licences the packages have to carry | Add licence texts, copyright notices, resource files and package licence fields, pending the owner licensing decision |
| #71 | Leave the development server out of the content security policy | Remove the development server from the production content security policy |
| #72 | Leave the AppImage alone when there is nothing to remove | Make AppImage and Flatpak scripts report no-op cases without rewriting artifacts |
| #73 | Update zune-jpeg so three-scan JPEGs decode correctly | Update the JPEG decoder and add a three-scan regression fixture |
| #74 | Collect the unreleased changes in the changelog | Add an Unreleased section describing the other packaging, update and documentation drafts |

Consider #74 after #63, #65, #67, #70, #71 and #68 because it describes them. #70 should remain a draft until the licensing question is settled.

### 1. Engine safety and output

#### 1.1 Recover or isolate stale partial files

- **Files and functions.** `create_output`, `shrink_epub_file`, `shrink_epub_with_options` and the cancellation write path introduced by #44.
- **Problem.** A killed run leaves a `.part` file and later runs skip that numbered slot. Possible risk. The no-replace fallback used by #43 on filesystems without hard links may still race because it rechecks the destination immediately before rename.
- **Change.** Define a stale-partial policy with age and ownership checks, or use unique temporary names that do not consume public output numbers. Preserve the no-overwrite guarantee.
- **Check.** Interrupt a write, rerun the same input and confirm that no finished-looking partial remains. Exercise the publishing path on filesystems without hard links, including network shares where available.

#### 1.2 Read unpacked Apple Books folders

- **Files and functions.** The input abstraction around `validate_epub` and the engine entry reader.
- **Problem.** A directory whose name ends in `.epub` is rejected with guidance to export a real EPUB.
- **Change.** Add a separate unpacked-book reader with depth, entry-count, size and symlink bounds. Write a real EPUB sibling rather than treating the directory as a zip file.
- **Check.** Round-trip an unpacked fixture, run EPUBCheck and test hostile directory trees. Confirm that ordinary folders still use the recursive discovery behavior from #45 and #46.

#### 1.3 Strengthen structural validation without claiming full EPUB validation

- **Files and functions.** `validate_epub` in `crates/shrinkpub-core/src/lib.rs`.
- **Problem.** A zip containing an empty or nonsensical `META-INF/container.xml` is accepted. The output remains a repack, but the error copy should not imply that every accepted zip is a fully valid EPUB.
- **Change.** Parse enough container XML to locate a rootfile and reject clearly broken structure. Keep validation shallow enough to accept unusual but readable books.
- **Check.** Test empty, malformed and missing container files alongside a minimal valid EPUB and an EPUB with uncommon container layout.

#### 1.4 Add a conservative disk-space preflight

- **Files and functions.** `create_output`, `shrink_epub_file` and the result handling in `src/routes/+page.svelte`.
- **Problem.** A user with little free space discovers the problem only after compression and a failed write. Exact output size is not knowable before compression.
- **Change.** Refuse or warn when the input size plus container overhead cannot fit in the destination. Keep the message explicit that this is a lower-bound check.
- **Check.** Run with deliberately limited free space and confirm a clear early refusal. Confirm that normal writes are unaffected.

#### 1.5 Integrate the optional output path across drafts

- **Files and functions.** `ShrinkReport`, `ShrinkOutcome`, the CLI result printer and `src/routes/+page.svelte`.
- **Problem.** #58 makes `output_path` optional, while #43, #45 and #47 also touch report and outcome consumers.
- **Change.** Update every consumer to handle no output path and add combined-branch tests for success, no-gain, cancellation and failure.
- **Check.** Run the workspace tests and exercise both CLI and window no-gain results with #43, #45, #47 and #58 applied together.

### 2. Container and library workflows

#### 2.1 Add an explicit option for operating-system leftovers

- **Files and functions.** The entry loop in `crates/shrinkpub-core/src/lib.rs` and `ShrinkOptions`.
- **Problem.** `__MACOSX`, `.DS_Store` and `Thumbs.db` entries are preserved even when they add dead weight.
- **Change.** Keep the safe default and add an explicit cleanup option, or remove entries only after proving that no manifest or content reference uses them.
- **Check.** Use fixtures with both referenced and unreferenced leftovers. Confirm that default output remains byte-compatible in payload and that the option removes only approved entries.

#### 2.2 Store raw compressed images when that is smaller

- **Files and functions.** The raw-copy and repack path in `crates/shrinkpub-core/src/lib.rs`.
- **Problem.** Already-compressed images that were deflated in the source keep the source compression method when copied. Possible risk. Storing them directly may reduce size.
- **Change.** Compare stored and deflated representations for copied JPEG, PNG and similar payloads, keep the smaller representation and verify payload identity.
- **Check.** Compare decompressed hashes before and after, then measure containers that deflate images. Keep the original method when deflate is smaller or equality makes the change unnecessary.

#### 2.3 Cache duplicate image encodes within a book

- **Files and functions.** The image replacement path in `crates/shrinkpub-core/src/lib.rs` and `crates/shrinkpub-core/src/image_codec.rs`.
- **Problem.** Byte-identical images at different entry names are re-encoded independently.
- **Change.** Add a bounded per-book cache keyed by a hash of the original payload. Reuse the encoded payload while retaining every entry and name.
- **Check.** Use a fixture with duplicate cover and page images. Count encode operations, confirm that all entries remain and verify that output bytes do not depend on cache eviction.

#### 2.4 Define the folder rerun policy

- **Files and functions.** Recursive discovery and skip-existing logic from #45 and #46.
- **Problem.** Generated outputs are excluded as inputs, but originals still gain another numbered output on every folder scan. Skipping all originals with an existing sibling would prevent deliberate quality comparisons.
- **Change.** Add a folder-scan policy such as skip, report or ask, with a visible already-shrunk state. Keep explicit single-file behavior unchanged.
- **Check.** Run the same folder scan twice, then request a different quality for one book. Confirm that the chosen policy is visible and deterministic.

#### 2.5 Add clean command-line cancellation

- **Files and functions.** The CLI entry point, `shrink_epub_cancellable` from #44 and the partial-file cleanup path.
- **Problem.** Ctrl-C stops the process abruptly and can leave a `.part` file. #44 adds engine cancellation for the window but does not by itself add a CLI signal path.
- **Change.** Cancel the active book, stop starting queued books and remove partial output before exiting.
- **Check.** Send SIGINT during a large image decode and between books. Confirm the exit status, absence of a finished-looking file and removal of partial output.

#### 2.6 Accept friendlier quality names

- **Files and functions.** The CLI quality parser and help text.
- **Problem.** Quality identifiers such as `veryhigh` are exact, while `very-high` is a natural spelling for users.
- **Change.** Accept hyphenated and canonical forms, normalize case if compatible and document the canonical names.
- **Check.** Add parser tests for every tier and confirm that existing scripts using canonical names continue to work.

### 3. Images and media

#### 3.1 Integrate and tune the image drafts together

- **Files and functions.** `crates/shrinkpub-core/src/image_codec.rs`, `crates/shrinkpub-core/src/quality.rs`, `crates/shrinkpub-core/src/jpeg_interleave.rs` and drafts #41, #48, #49, #51, #60 and #61.
- **Problem.** The drafts branch from the same base and each assumes the earlier image path. #60 adds DCT buffering while #51 allows a large pixel budget per batch.
- **Change.** Let exact-palette output bypass the #49 saving floor, compare #48 exact output against the adaptive lossy output from #61, attach #41 profile data to the final selected bytes and retune the #51 worker or pixel budget for #60 memory use.
- **Check.** Run the combined branches across the sample corpus. Verify SSIM, profile handling, byte-identical output across worker counts and peak memory on large scans.

#### 3.2 Add conservative SVG minification

- **Files and functions.** The text and SVG path in `crates/shrinkpub-core/src/lib.rs`, building on #47.
- **Problem.** Deflating stored SVG captures a large gain, but comments and whitespace remain. Possible risk. Further minification may help text-heavy formula books.
- **Change.** Add an optional conservative pass for comments and whitespace. Treat coordinate rounding and embedded base64 raster recompression as separate, rendering-sensitive steps.
- **Check.** Render before and after pages, compare formula diagrams and run EPUBCheck. Keep original SVG whenever the minified result is not smaller or rendering changes.

#### 3.3 Set a policy for WebP and animated GIF

- **Files and functions.** `crates/shrinkpub-core/src/image_codec.rs` and any manifest rewrite path.
- **Problem.** WebP and animated GIF are passed through. The known samples are tiny, so the benefit does not yet justify broad transcoding.
- **Change.** Add support only with a measured win. Lossless GIF handling must preserve timing, disposal and looping. Lossy WebP transcoding must update manifest and content references safely.
- **Check.** Use static and animated fixtures, compare frames and timing, validate references and measure size and quality before enabling the feature.

#### 3.4 Add page-aware downscaling

- **Files and functions.** `crates/shrinkpub-core/src/quality.rs` and new OPF, XHTML and CSS layout parsing.
- **Problem.** Width caps ignore tall images, viewport metadata and fixed-layout page dimensions. A blanket pixel cap would damage some books.
- **Change.** Derive image limits from page and viewport metadata where available and retain conservative defaults for reflowable books.
- **Check.** Test fixed-layout and reflowable fixtures with tall scans, then render representative pages at the intended reading size.

#### 3.5 Define color-management edge cases

- **Files and functions.** `crates/shrinkpub-core/src/image_codec.rs` and the profile handling in #41.
- **Problem.** Gamma-2.2 profiles are retained safely but increase size. CMYK images without a profile are converted to RGB. Possible risk. A color-managed conversion would improve fidelity but requires an ICC engine.
- **Change.** Decide whether unprofiled CMYK should pass through, convert with a documented policy or use a color-management library.
- **Check.** Compare calibrated output for CMYK, greyscale and wide-gamut fixtures. Confirm that profiles are never attached to an incompatible output color space.

#### 3.6 Explain media-heavy outcomes

- **Files and functions.** `ShrinkReport`, `ShrinkOutcome` and result rendering in `src/routes/+page.svelte`.
- **Problem.** Audio and video are copied unchanged. A media-heavy book can save about 1 percent while creating another large file.
- **Change.** Report when most of the book is unchanged media and show the copied media size where practical. Do not promise a precise target-size estimate.
- **Check.** Use a book dominated by audio and video. Confirm that the note appears only when relevant and that the copied payload remains byte-identical.

#### 3.7 Add preview before writing

- **Files and functions.** A new preview API in `crates/shrinkpub-core/src/lib.rs` and `src/routes/+page.svelte`.
- **Problem.** The window cannot show a representative before-and-after image at the selected tier.
- **Change.** Decode a representative picture without creating output and show the result in a compact preview.
- **Check.** Confirm that preview creates no `.part` or final file. Check the preview at 700x560, 540x420 and 200 percent zoom.

#### 3.8 Add bounded per-tier savings estimates

- **Files and functions.** Engine sampling in `crates/shrinkpub-core/src/lib.rs` and estimate display in `src/routes/+page.svelte`.
- **Problem.** Users cannot compare likely savings before choosing a tier. Exact prediction is unreliable.
- **Change.** Sample a bounded set of images, estimate a range and label it as an estimate with a strict CPU and time budget.
- **Check.** Compare estimates with completed runs across image-heavy, text-heavy and media-heavy books. Verify that estimation does not dominate small jobs.

#### 3.9 Make quality attempts identifiable

- **Files and functions.** Output naming in the engine and attempt display in `src/routes/+page.svelte`.
- **Problem.** Outputs named `(shrunk)`, `(shrunk 2)` and `(shrunk 3)` do not identify the quality tier, and the row shows only the newest result.
- **Change.** After the owner chooses a policy, include the tier in new names, keep attempt history or add a comparison view. Preserve collision safety and existing files.
- **Check.** Produce several tiers for one book and confirm that each result is identifiable. Check long names, existing outputs and the 540x420 layout.

### 4. Desktop experience and accessibility

#### 4.1 Improve small-window rows and show the output name

- **Files and functions.** `src/routes/+page.svelte` and its row styles.
- **Problem.** Below about 560 px, quality, Show and trash controls leave little room for the title. Finished rows do not show the actual sibling name, which matters when collisions add numbers.
- **Change.** Use a responsive row layout and reveal the output name in a detail line or attempt history without truncating the title.
- **Check.** Review 700x560, 540x420, long names, emoji and 200 percent zoom. Verify keyboard focus and screen-reader labels after the layout change.

#### 4.2 Contain focus inside modal dialogs

- **Files and functions.** `src/routes/+page.svelte`, `src/lib/keyboard.ts` and `src/routes/+layout.svelte`.
- **Problem.** In WebKit, Tab leaves the Settings dialog after the quality menu and reaches title-bar controls behind it. #54 makes controls reachable but does not by itself trap dialog focus.
- **Change.** Trap focus within open dialogs, restore focus to the invoking control and include dynamically added buttons.
- **Check.** Run keyboard-only walks in WebKit, Chromium and the native window. Test Settings, update notices and error notifications.

#### 4.3 Fix notification stacking and footer overlap

- **Files and functions.** The shared `system7-ui` notification component, `src/routes/+layout.svelte` and `src/routes/+page.svelte`.
- **Problem.** Notifications use fixed 70 px spacing and can overlap. They also cover the footer and, with #63, the update notice for several seconds.
- **Change.** Fix stacking in the shared component and choose placement that cannot cover primary controls. Avoid a fragile local offset in one screen.
- **Check.** Trigger multiple failures and an update notice together at 700x560 and 540x420. Confirm that every notification action remains reachable.

#### 4.4 Handle window close during active work

- **Files and functions.** The window close handler and the job registry introduced by #44.
- **Problem.** Closing during work has no confirmation, can leave `.part` files and gives no way to cancel queued jobs cleanly.
- **Change.** Ask before closing active work, or cancel active and queued jobs and wait for partial-file cleanup before closing.
- **Check.** Close with one active and one queued book. Confirm that no output appears later and no stale partial remains.

#### 4.5 Treat permanent format errors as permanent rows

- **Files and functions.** Row state and rendering in `src/routes/+page.svelte`.
- **Problem.** A broken book still shows a quality dropdown even though changing quality cannot make the file valid.
- **Change.** Hide or disable quality controls for permanent format errors and offer an explicit retry action.
- **Check.** Open an invalid file and a damaged EPUB. Confirm that the row explains the problem and that retry remains available for transient failures.

#### 4.6 Refine the empty state and Settings layout

- **Files and functions.** `src/routes/+page.svelte` and its styles.
- **Problem.** The empty window is functional but bare, the current default quality is hidden in Settings and the Settings dialog has unused space. The drop target is a thin text glyph among bitmap icons.
- **Change.** Add a restrained inset drop area, show the default quality in the footer, tighten the Settings layout and use a matching drop icon. Keep double-click file selection from #64.
- **Check.** Compare both supported window sizes, keyboard focus, high contrast and 200 percent zoom. Avoid turning a single blank click into a file dialog without a separate decision.

#### 4.7 Add an optional completion summary for screen readers

- **Files and functions.** `src/routes/+page.svelte` and native window focus events.
- **Problem.** The live region announces state changes, but returning to the window does not announce the saved amount. Possible risk. A focus-triggered summary would help without adding visual noise.
- **Change.** Add an optional polite announcement when focus returns after background completion.
- **Check.** Verify with a real screen reader on each supported platform. Browser-only checks cannot confirm native announcement behavior.

#### 4.8 Add an About panel

- **Files and functions.** `src/routes/+page.svelte`, the Tauri version API and the resources API used by #70.
- **Problem.** Settings shows no application version, there is no manual update check and licence texts are not visible in the app.
- **Change.** Add an About panel with the version, a Check Now action using the forced update check from #65 and the licence texts shipped by #70.
- **Check.** Verify the panel with updates enabled and disabled, with #70 resources present and at 540x420.

#### 4.9 Offer the matching update asset

- **Files and functions.** `updateChecker.ts`, `updates.rs` and the update notice actions.
- **Problem.** The update flow opens the general release page rather than selecting the package for the running system.
- **Change.** Add a pure function that selects a release asset by operating system and architecture, with a release-page fallback and a specific download label.
- **Check.** Test all published asset patterns, prereleases, missing assets and unsupported architectures.

### 5. Updates and stored state

#### 5.1 Migrate legacy update keys and handle release notes

- **Files and functions.** `updateChecker.ts`.
- **Problem.** `updateChecker.lastCheck` and `updateChecker.skippedVersion` do not use the `shrinkpub.*` namespace. Renaming them without migration would show a skipped version again. Release notes are fetched but never displayed.
- **Change.** Migrate old keys while preserving skipped-version behavior, then either display release notes or stop fetching them.
- **Check.** Test storage containing only old keys, only new keys, both and neither. Confirm that disabling and re-enabling checks follows #65.

#### 5.2 Add a lifetime savings total

- **Files and functions.** Settings storage and result handling in `src/routes/+page.svelte`.
- **Problem.** Savings are shown per result but are not accumulated between sessions.
- **Change.** Persist a lifetime total with a clear label, safe integer handling and a reset action if the owner wants one.
- **Check.** Reload the app, process no-gain and failed books and confirm that only successful savings are added. Check formatting for large values.

### 6. Packaging and distribution

#### 6.1 Complete file-manager integration across platforms

- **Files and functions.** `src-tauri/src/opened.rs`, `take_opened_paths`, `src-tauri/tauri.conf.json`, `src-tauri/tauri.windows.conf.json` and `scripts/build-flatpak.sh`.
- **Problem.** #57 handles macOS open events and avoids default Windows association. Linux desktop templates can still omit `%F`, a second launch is not unified with the first instance and the Flatpak script rewrites `Exec=` independently.
- **Change.** Add package-specific Linux desktop templates with `%F`, hand files from later launches to the running instance and preserve the Flatpak rewrite. Add a Windows Open With template only if the owner wants it without taking over the default handler.
- **Check.** Open books from each platform file manager, launch a second instance with paths and verify the Flatpak desktop file after packaging.

#### 6.2 Set publisher and crate authorship after the owner decision

- **Files and functions.** `src-tauri/tauri.conf.json`, `src-tauri/Cargo.toml`, the root `Cargo.toml` and the other crate manifests.
- **Problem.** Package metadata falls back to an identifier because `bundle.publisher` is unset. Workspace authorship is unused and causes a Cargo warning. Setting the publisher also changes the Windows installer registry key used to remember the install folder.
- **Change.** Set the approved publisher and either inherit workspace authorship or remove the unused field. Document the Windows registry-path change.
- **Check.** Build each package, inspect maintainer and publisher metadata and confirm that Cargo no longer warns. Test upgrade and uninstall behavior on Windows.

#### 6.3 Generate complete dependency notices

- **Files and functions.** A new `scripts/generate-licenses.sh`, `Cargo.lock`, `package-lock.json` and `bundle.resources` in `src-tauri/tauri.conf.json`.
- **Problem.** #70 covers ShrinkPub and imagequant, but other Rust crates and production npm packages also carry notice requirements. Hand-maintained notices will drift with dependency updates.
- **Change.** Generate a deduplicated notice bundle from the locked Rust and npm dependency graphs. Read each component's licence files, fail when text is missing and write the result outside `build/` so it is shipped as a resource.
- **Check.** Run the generator from a clean checkout, update a dependency and confirm that the bundle changes. Inspect the generated files inside each package.

#### 6.4 Add AppImage system-library notices

- **Files and functions.** `scripts/appimage-system-libraries.sh` and the AppImage resource bundle.
- **Problem.** The AppImage takes WebKitGTK, GTK and related libraries from the build runner. Their licences and notices are not yet collected.
- **Change.** Collect the bundled libraries' copyright and licence files, including LGPL notices, and ship them with the image.
- **Check.** Inspect the AppImage contents and verify that every bundled system library has a corresponding notice.

#### 6.5 Add the Debian copyright file

- **Files and functions.** `src-tauri/tauri.conf.json` under `bundle.linux.deb.files`.
- **Problem.** The Debian package lacks the expected DEP-5 `/usr/share/doc/shrink-pub/copyright` file.
- **Change.** Add the file after #67 because both change `bundle.linux.deb`. Map ShrinkPub's MIT files and imagequant's GPL-3.0-or-later notices, with pointers to the common licence and #70 resources.
- **Check.** Build the `.deb`, verify the installed path and validate the DEP-5 structure and licence pointers.

#### 6.6 Replace imagequant if the owner chooses a permissive licence path

- **Files and functions.** `Cargo.toml`, `crates/shrinkpub-core/src/quality.rs` and the PNG quantization path.
- **Problem.** imagequant is GPL-3.0-or-later. Keeping it requires GPL distribution terms, while the project metadata currently says MIT.
- **Change.** If the owner rejects GPL distribution, evaluate a permissive quantizer and measure the PNG size and quality tradeoff before replacing it.
- **Check.** Compare the same corpus at every tier, verify palette quality and exact-palette behavior from #48 and confirm the replacement licence.

#### 6.7 Build release notes from the changelog

- **Files and functions.** `.github/workflows/release.yml` and `CHANGELOG.md`.
- **Problem.** Automatic release notes list dependency bumps instead of user-facing changes.
- **Change.** Use the matching changelog section as release text and add the source pointer and unsigned-package notice required by the chosen licensing path.
- **Check.** Generate a draft release and confirm that it contains the intended entries, source location and package notice.

#### 6.8 Ship command-line binaries with releases

- **Files and functions.** `.github/workflows/release.yml` and the CLI release build.
- **Problem.** The command-line program is not included in release assets, despite its value for large libraries.
- **Change.** Build and attach a `shrinkpub` binary for each supported platform with checksums.
- **Check.** Download each asset, run its version and help output and shrink a fixture with `--locked` equivalent release dependencies.

#### 6.9 Improve Flatpak metadata

- **Files and functions.** The Flatpak metainfo file.
- **Problem.** The metadata lacks a screenshot and release-page links.
- **Change.** Add a remote screenshot and release URLs using AppStream fields.
- **Check.** Build the Flatpak and run the repository or AppStream validation used by the release pipeline.

#### 6.10 Improve the macOS disk image presentation

- **Files and functions.** `src-tauri/tauri.conf.json` under the macOS DMG configuration.
- **Problem.** The disk image uses the plain bundler layout.
- **Change.** Add a background, application icon and Applications arrow without changing the package contents.
- **Check.** Mount the image and verify the layout at common resolutions. Keep this below functional packaging work.

#### 6.11 Make the Flatpak smoke test identify the app

- **Files and functions.** `scripts/test-flatpak.sh`.
- **Problem.** The script passes when any visible window appears and prints the expected title only at the end.
- **Change.** Assert the expected process or window title and report the observed title immediately on failure.
- **Check.** Run against a dummy visible window and the real app. Confirm that the dummy fails and the app passes.

#### 6.12 Offer an offline Windows installer option

- **Files and functions.** The Windows bundler configuration and installer templates.
- **Problem.** The installers download the WebView2 bootstrapper when the runtime is missing.
- **Change.** Provide an offline installer variant that bundles the runtime and document its larger size.
- **Check.** Install on a Windows system without WebView2 and without network access. Measure the installer size difference.

### 7. Documentation and repository hygiene

#### 7.1 Remove tracked local files and unused assets

- **Files and functions.** `.idea/`, `.claude/settings.json`, `src-tauri/icons/android`, `src-tauri/icons/ios`, `Square*.png` and `StoreLogo.png`.
- **Problem.** Local editor configuration is tracked despite ignore rules, and mobile icons and store images are not used by the current packages.
- **Change.** Remove tracked local configuration and unused assets while retaining ignore rules for editor files.
- **Check.** Confirm that a clean checkout still builds and packages every supported target.

#### 7.2 Refresh stale documentation and CI comments

- **Files and functions.** `MODERNIZATION.md`, `ci.yml` and `zai-code-review.yml`.
- **Problem.** The modernization plan uses an old engine command name and stale filesystem limits. CI comments describe an old platform assumption and an unrelated pull request.
- **Change.** Update the documents after the related drafts merge and remove review-specific references from CI comments.
- **Check.** Compare documented commands and architecture with the current tree and run the documentation checks used by CI.

#### 7.3 Reduce Tauri capabilities to what the window uses

- **Files and functions.** The Tauri capability files and `src-tauri/tauri.conf.json`.
- **Problem.** Some window permissions are already in the default set, while the opener default grants unused URL schemes. Removing permissions before the window drafts settle could break update, Show or file-opening behavior.
- **Change.** Audit each permission after the window work merges, remove redundant grants and add a configuration test for the commands the window actually calls.
- **Check.** Exercise update checks, Settings, Show, file opening and external release links with the reduced capability set.

### 8. Verification still needed

#### 8.1 Verify native behavior and packaged artifacts

- **Files and functions.** `src-tauri/tauri.conf.json`, `src-tauri/tauri.windows.conf.json`, `scripts/build-flatpak.sh`, `scripts/appimage-system-libraries.sh`, `scripts/test-flatpak.sh` and the release workflow.
- **Problem.** Native Windows and Linux behavior, unsigned-package dialogs, real screen-reader output, `tauri dev`, some package contents and the real tools behind the packaging scripts were not fully checked.
- **Change.** Add a platform matrix or documented manual pass for #57, #68, #70, #71 and #72. Include package-content assertions and a development-server check.
- **Check.** Install and open packages on macOS, Windows and Linux, open EPUBs from each file manager, inspect licences and resources, run the development server and complete a screen-reader pass.

#### 8.2 Simulate failures during file publication

Use a fault-injecting writer or an isolated small filesystem. Interrupt the final write, deny access to the output folder, move the source during processing and remove the destination before rename. Run two jobs that want the same final name. Check that a failure leaves the original and any competing output intact, removes its own partial file and gives an actionable reason in the CLI and the window.

#### 8.3 Bring the size limit to the window

Use the same tier search as #66. Let people enter a limit in MiB, cancel a trial, and see the quality and pass currently being measured. Test an impossible limit, an input already under the limit and a large scan. Confirm that only the final successful pass creates a file and that an impossible limit explains the result without leaving a copy.

### Questions for the owner

1. Should ShrinkPub keep imagequant and distribute under GPL-3.0-or-later, buy a commercial licence, or replace it with a permissive quantizer? This affects #70.
2. Which publisher name and contact email should appear in package metadata, and is the resulting Windows installer registry-key change acceptable?
3. Should ShrinkPub appear only under Open With, be offered as an alternative handler, or become the default EPUB application? #57 currently avoids taking over the Windows default.
4. What is the oldest macOS version that must work? The bundle declares 10.13, while the window uses `color-mix()` and current Svelte output.
5. When #45 uses `--output-dir` and #58 finds no savings, should the target folder contain no file for that book or an unchanged copy?
6. When a finished book is shrunk at another quality, should earlier outputs remain without comment, be explained in the window, be moved only after confirmation, or should new names include the tier?
7. For recursive folder scans, should originals with an existing shrunk sibling be skipped, reported, processed again or controlled by a setting?
8. Should unpacked Apple Books folders be supported as input, and where should the resulting EPUB be written when the directory itself ends in `.epub`?
9. Should ShrinkPub clean stale `.part` files automatically, and if so, what age and ownership evidence is enough to avoid interfering with another run?
10. Should operating-system leftovers be removed by default, only through an explicit option, or only after reference checks?
11. What should happen to CMYK images without a profile? Should they pass through, convert with a documented policy or use a color-management engine?
12. Should release assets include command-line binaries for supported platforms?
