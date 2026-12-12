[简体中文](README.md) | [English](README_EN.md)

# Cenro · 岑序

![Cenro: every format, one shelf](docs/assets/cenro-banner@2x.png)

Reads local files only by default: no account, no book recommendations; your reading history is a single SQLite file on this machine. Core reading is fully offline; the app goes online only when you configure WebDAV backup yourself.

[Product page](https://lingmeng.net.cn/apps/cenro/) · [Download for Windows / Android](https://github.com/Lumivox-wiz/Cenro/releases/latest) · [Gitee mirror](https://gitee.com/Lumivox/cenro/releases) · [Changelog](CHANGELOG.md) · [Report an issue](https://github.com/Lumivox-wiz/Cenro/issues)

**v1.0.2** (2026-12-12) · Installable builds for Windows and Android · [GPL-3.0-or-later](LICENSE) · Tauri 2 + React 19

![Shelf](docs/screenshots/shelf.png)

<p align="center"><sub>Shelf: grid view (sample library).</sub></p>

---

## Why it exists

Most readers on the market are tied to book sources, accounts and sync. I wanted one thing:
**read the files I already have, and remember where I stopped**. So Cenro makes these trade-offs:

| | |
|---|---|
| Local files only | No online book sources, and none are planned; books come from disk and stay on disk after reading |
| One format-agnostic shelf | Novels / comics / documents share a single shelf; each book belongs to exactly one category |
| Traces that last | Bookmarks, highlights, notes and tags are stored locally, exportable and importable |

## Interface preview

![Reading and annotations](docs/screenshots/reader-annotations.png)

<p align="center"><sub>Reading page and annotation panel: select text to write a note; filter by type on the right.</sub></p>

## What it can read

| Type | Formats |
|---|---|
| Novels | `.txt` `.html` `.htm` `.xhtml` `.epub` `.mobi` `.prc` `.azw3` `.azw` `.fb2`; `.md` / `.markdown` (rich text, scroll-only, no pagination) |
| Comics | `.cbz` `.cbr` `.cbt` `.cb7`, a `.zip` containing ≥ 3 images, a folder with ≥ 3 images in the same directory, image-based `.mobi` |
| Documents | `.pdf`, `.ofd` (per-page SVG), `.docx` / `.rtf` / `.mhtml` / `.mht`, `.xlsx` |

MOBI and ZIP are classified by content: 3 or more image records use the comic reader; otherwise they are treated as text books.
**Not supported**: DRM-protected files, KF8 reflowable AZW3, `.doc` / `.ppt` / `.pptx` / `.xls`, CHM / DjVu.

## Shelf

- Grid / list views; books without covers get a text cover generated from the title (hue hashed from the title, stable for the same book)
- Filter by format family (All / Recently read / Text / Ebooks / Documents / Comics / PDF), search by title and author, three sort orders
- **Tags**: an axis orthogonal to categories. Categories are determined by format, so a book can occupy only one; tags are applied by you, can be filtered from the sidebar, and can combine with categories ("Comics + To read")
- Context menu (long-press on mobile): Open / Show in folder / Edit info / Tags / Remove / Delete; `Shift+F10` also works on desktop
- **Batch**: after multi-select, move books to the private shelf or **copy** them to a chosen folder (duplicate names get `(1)`, never overwritten)
- Drag files or folders anywhere onto the window to import; re-dropping an imported book does not duplicate it
- Cache statistics and cleanup, bulk cover rebuild, reading stats (on shelf / reading / finished / category distribution / last 7 days)

## Reading

Six reading views share one toolbar, progress model and shortcut semantics:

| View | Covers |
|---|---|
| Text | TXT · MOBI · PRC · AZW3 · AZW · FB2 · Markdown · DOCX · RTF · MHTML · XLSX |
| Rich text | HTML · XHTML |
| Ebook | EPUB |
| PDF | PDF (pdf.js) |
| Layout documents | OFD (per-page SVG) |
| Comics | CBZ · CBR · CBT · CB7 · ZIP · image folders |

- Paginated (CSS multi-column with measured column width) and continuous scroll modes; progress is stored in the same coordinate system, so reopening returns to the same place
- In-chapter link navigation for EPUB; **footnotes open in place**—tap the number marker and the note floats beside it instead of "jump away and find your way back"
- PDF: single/double page, continuous scroll, zoom, outline tree, text-layer search
- Comics: Japanese / Western reading direction, single/double page, webtoon mode
- Every reading page has built-in shortcut help (top bar `?`) listing only the keys that actually work in the current format

## Annotations

- **Bookmarks**: all formats, renameable, sortable by position / time, deduplicated at the same position, 6-second undo after deletion
- **Text highlights and notes**: selecting body text reveals "Highlight / Note"; covers **TXT / HTML / EPUB / PDF**.
  Anchors store a "character range within the chapter", so changing font size, line height, font, pagination or scrolling never shifts them;
  before drawing, the original text is verified—if the book content changed, nothing is drawn rather than drawing on the wrong sentence;
  PDF stores "page number + normalized rectangle", so zooming, resizing the window or switching single/double page never misplaces it (scanned files have no text layer, so text cannot be selected)
- Panel filters by type (All / Bookmarks / Highlights / Notes); tapping an entry **jumps precisely to the page containing the mark**; tapping a highlight in the body shows the note again
- **Export** Markdown / CSV / JSON: the first is for humans (blockquotes = original text, body paragraphs = your notes), JSON stores raw database values and **can be imported back**; import deduplicates by "type + position + anchor + note + original text"

## Search

- In-book full-text search covers **12 formats**, with chapter names and context in hits, and click-to-jump
- PDF uses the pdf.js text layer: extract text page by page, collapse whitespace, convert full-width to half-width, then match; cached per page, capped at 200 results
- Scanned PDFs and comics have no text layer; the panel states the reason instead of returning an empty result

## Private shelf

- Six-digit PIN (Argon2id hash), optional auto-lock timeout; enter by long-pressing the shelf title for 0.8 seconds
- While locked, private books do not appear in the shelf, search, sorting, category counts or statistics; covers are moved out of the public directory
- Backups **exclude** annotations and notes of private books by default
- **Visibility isolation only, no file encryption**: it stops someone who picks up the device and browses for a moment, not forensics

## Backup and migration

- Local zip backup (including "Quick backup" to the app data directory), WebDAV upload / list / restore / delete, automatic cleanup beyond the retention count
- Restore only overwrites the database and covers, **never book files**; after moving to another machine, cover paths are re-pointed automatically by `<book_id>.jpg`
- Annotations have a separate channel: export JSON → import it for the same book on another machine

## Appearance and accessibility

- Dark / light themes follow the system; the reading area can independently use one of four paper themes: light / dark / eye-care / pure black
- Optional "liquid glass" material, orthogonal to the theme; shelf background images support fit / opacity / blur / paper-tint scrim, and a dominant color is extracted to derive accent colors (contrast computed separately for light and dark)
- Continuous-curvature rounded corners (`corner-shape: squircle`, falling back to normal rounded corners where unsupported)
- **Custom fonts** (desktop): choose one font file for Chinese and one for Western text; the Western font comes first in the stack and Chinese characters fall through to the Chinese font
- Accessibility: `F6` cycles focus between the top and bottom bars, page position is announced via `aria-live`, and the Android back button navigates up one level at a time

## Installation

Download from [**Releases**](https://github.com/Lumivox-wiz/Cenro/releases/latest):

| Platform | File | Notes |
|---|---|---|
| Windows | `Cenro_<version>_x64-setup.exe` | Installs into the current user directory; no administrator required |
| Windows | `Cenro-<version>-win-x64-portable.exe` | Portable, no installation |
| Android | `Cenro-<version>-android-arm64.apk` | arm64-v8a only |

If GitHub is slow or unreliable in your region, use the Gitee mirror: [gitee.com/Lumivox/cenro](https://gitee.com/Lumivox/cenro)
— code, tags and **installers** are all there ([Releases](https://gitee.com/Lumivox/cenro/releases)).

The app is not listed on any app store. Windows requires WebView2 (bundled with Windows 11; on Windows 10, install the
[Evergreen Runtime](https://go.microsoft.com/fwlink/p/?LinkId=2124703) once if missing).
On first launch, a copy of "Cenro User Guide" is placed on the shelf, covering import, reading, annotations, search, privacy and troubleshooting; delete it and it will not come back.

## Building from source

Requires Node 20.19+, Rust 1.85+ (edition 2024); Windows also needs MSVC build tools and WebView2.

```bash
npm install
npm run tauri dev
```

Checks:

```bash
npx tsc --noEmit                 # frontend types
npm run build                    # frontend output (prebuild syncs pdf.js assets first)
cd src-tauri && cargo test       # Rust unit tests (count is not hard-coded; see output)

npm run dev                      # in a separate terminal
npm run smoke                    # drive the eight readers and main interactions in a browser
```

`npm run smoke` is driven by `scripts/smoke.mjs`, uses headless Edge against the development fake backend on `localhost:1420`,
and asserts step by step: shelf → TXT / MD / DOCX / XLSX / EPUB / PDF / OFD / Comics (eight readers) → bookmarks and text selection →
tags → batch bar → the eight settings pages. Any failure exits with code 1. It replaces the old practice of clicking through every format after changing one line of shared code.

Packaging:

```bash
npm run tauri build -- --bundles nsis     # Windows installer
bash scripts/build-android.sh             # Android (JDK 17 + SDK 36 + NDK 27)
```

> `cargo build --release` **does not embed `dist/`**; the program will try to connect to devUrl and you get a black window.
> Always verify with `npm run tauri build`. The "sync assets" step in the Android script cannot be skipped either:
> `npx tauri android build` will not copy the new frontend output into `gen/android/app/src/main/assets`.

## Where data lives

Windows: `%APPDATA%\com.lumivox.cenro\`; Android: app-private directory (deleted on uninstall).

| Path | Contents |
|---|---|
| `cenro.db` | Books, library roots, progress, annotations, tags (WAL mode) |
| `covers/` · `private_covers/` | Cover thumbnails (the latter for private books, moved out of the former) |
| `comic_cache/` · `epub_cache/` | On-demand extracted pages and chapter assets; trimmed to 1.5 GB by LRU at startup |
| `inbox/` · `books/` · `incoming/` | Copies imported and received via "Open with another app" |
| `backups/` · `backup.json` | Local backup packages; WebDAV configuration (no password) |
| `secret-webdav.bin` | WebDAV password: DPAPI-encrypted and bound to the current user on Windows; stored in the app-private directory with 0600 permissions on Android and other platforms, without additional encryption |
| `privacy.json` · `manual/` · `logs/` | PIN configuration, bundled manual copy, runtime logs (2 MB rotation) |

> The WebDAV password is never written into `backup.json`. On Windows it is encrypted with DPAPI and bound to the
> current user; on Android and other platforms it is kept in the app-private directory with 0600 file permissions,
> without additional encryption (and without an OS credential store). The settings page can only save, clear and
> query whether a password is configured; it cannot read the original password. Legacy plaintext configurations are
> migrated automatically at startup; if migration fails, the original file is kept, the settings page shows a warning,
> and migration retries on the next launch.

## Compatibility

| Platform | Requirement | Notes |
|---|---|---|
| Windows | 10 1803+ (64-bit) | Requires WebView2 **109+**; downloads automatically if missing, and installers below 109 launch an update first |
| Android | 8.0+ (API 26) | `arm64-v8a` only; x86 emulators cannot install it. **WebView requires Chrome 100+**; on older versions the app swaps in a native explanation page (see below) |
| macOS / Linux | Unverified | CI workflows exist but have not been run; no signing or notarization |

**Fallback strategy for older engines** (WebView2 follows the system; some machines are stuck on 109 / 2023-01):

- The build target is pinned to `chrome100`, conservative at the syntax level;
- pdf.js v6 touches `Iterator` and `Promise.withResolvers` at module top level; both are polyfilled in
  `src/lib/polyfills.ts`, otherwise the entry chunk throws immediately and the window goes black;
- New CSS features all have fallbacks: `corner-shape` is wrapped in `@supports`, `color-mix()` is preceded by a plain color
  (older engines drop the later line without affecting appearance), and `text-wrap: balance` falls back to normal wrapping;
- If it really cannot start, the window is not pure black: a static placeholder in `index.html` prints the error in the window;
  if the frontend sends no message within 8 seconds, the Rust side writes possible causes to the log.

**Old Android WebViews do not just show you a black screen**: at startup the app reads the Chrome major version of the system
WebView; below 100 it swaps in a native explanation page (rendered natively, so it is guaranteed to draw) saying "update Android
System WebView from your app store", with a button that opens the store listing. If the version cannot be read, the app allows
startup—better to fail where the error is visible than to block working devices because of a non-standard UA.

**One known cause of display corruption / black screens**: some Intel integrated GPUs (and remote desktop / VMs) fail on WebView2's
GPU compositing path. The bundled "Compatibility Mode.bat" (source in `scripts/`) starts the app with
`WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--disable-gpu` to bypass the compositor.
It affects only that process; it does not change system settings or write to the registry.

## Documentation

| File | Purpose |
|---|---|
| [CHANGELOG.md](CHANGELOG.md) | Changelog and versioning policy |
| [docs/GITHUB.md](docs/GITHUB.md) | Tagging, publishing releases, and paths that must not enter the repository |

Development specifications, audits and gap reviews are internal material and are not published with the repository.

## Tech stack

Tauri 2 · React 19 · TypeScript · Vite. Rust handles scanning, extraction, covers, SQLite and all format parsing;
the frontend handles rendering and interaction. Icons use Lucide; styling is centralized CSS with Design Tokens.

Key dependencies: `rusqlite` (bundled), `zip`, `image`, `roxmltree`, `encoding_rs`, `pdfjs-dist`,
`argon2`, `tauri-plugin-single-instance`.

pdf.js was chosen over pdfium based on measurements: a 720-page / 103 MB scanned file renders its first screen in 995 ms,
renders a page in 7–13 ms, keeps the JS heap at 30 MB with no gradual leak, and avoids shipping a separate dynamic library for each of three platforms.

## License

**GNU General Public License v3.0 or later** · Copyright © 2026 Lumivox

`LICENSE` contains the **verbatim** GPL-3.0 text (no additions or deletions, so GitHub recognizes it correctly);
the "or later" clause and copyright holder are stated here and in the `license` fields of `package.json` / `Cargo.toml`.

You may use, modify and distribute it freely, including commercially; but **if you distribute modified versions or binaries,
you must provide the complete source code** under the same license. The software is provided "as is", without any warranty—GPL
sections 15 and 16 cover this in full.

Third-party components (direct dependencies only; see `Cargo.lock` and `package-lock.json` for the full list):
Tauri (MIT/Apache-2.0), React (MIT), pdfjs-dist (Apache-2.0), Lucide (ISC),
rusqlite (MIT), sevenz-rust / zip / image / roxmltree (MIT/Apache-2.0), and
**unrar-rs** (Apache-2.0 + UnRAR additional terms; full text in
[`src-tauri/resources/licenses/unrar-rs-LICENSE.txt`](src-tauri/resources/licenses/unrar-rs-LICENSE.txt)).

> The unrar-rs terms require distributing that file with binaries. To cover forms without an "installation directory",
> the full text is also compiled into the program: **every build can read it under "Settings → About → Open-source licenses"**,
> and installed builds also keep a copy under `resources/licenses/` in the install directory.

The names "岑序" and "Cenro" and the mountain logo are not covered by the license—you may fork the code, but please use a different name and icon.
