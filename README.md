# PhotoLite Viewer

PhotoLite is a small, native Rust photo viewer for Windows 10 x64. It uses Win32/GDI for the UI instead of a browser or cross-platform UI framework, and keeps the default decoder set limited to JPEG, PNG, WebP, BMP, and QOI.

## What it does

- Opens one or many images from the command line, Explorer, or the multi-select **Open** dialog (`O`). With one photo selected, it finds up to 10,000 supported images in that folder so **Previous**, **Next**, or **← / →** can browse the set; navigation stops at the first and last photo.
- Uses a full-window photo canvas with no toolbar or status panel. Dark-keylined Previous/Next chevrons sit at the sides and appear only while the pointer is over the photo; they have no circular button background. The native title bar uses Windows dark mode and rounded corners where supported.
- Embeds the selected rounded-corner, multicolor PhotoLite icon in the Windows executable and uses it for the window and installer shortcuts.
- Keeps **O** to open, **← / →** to browse, **+ / −** and pointer-anchored wheel zoom, **Home** to fit, and drag-to-pan when zoomed. Double-buffered painting reduces flicker.
- Keeps the last photo on canvas until the next preview is ready, avoiding an empty flash during navigation. It then replaces the preview with one top-down BGRA display buffer; large images are reduced to a maximum 2048 px long edge and the full-resolution source is discarded. Large sequential JPEGs use native reduced-resolution IDCT decoding before pixel conversion; progressive and unsupported JPEG variants retain the existing bounded decoder path.
- Applies EXIF orientation from JPEG metadata, including for reduced-resolution JPEG decodes.
- Decodes off the UI thread with one bounded Rust worker, prioritizing the selected photo and prefetching one likely neighbor in the current navigation direction. Results use a bounded 32 MiB / 4-entry LRU cache and a small bounded work/result queue.
- Keeps input handling bounded: files over 256 MiB, images over 100 megapixels, dimensions over 32,768 px, and decoded pixel buffers over 256 MiB are rejected. Codec-internal scratch memory can vary, so large decodes are serialized and never kept at full resolution in the cache.
- Uses fit-to-window by default. **+ / −** or the mouse wheel zoom; **Home** resets fit.

The UI appears before decoding begins, so startup is non-blocking. The `<1 s` cold-open goal is for typical local images and hardware; it is not a hard timing guarantee for unusually large, corrupt, slow-storage, or unsupported files. The viewer deliberately keeps a screen-sized raster rather than retaining a full 4K/8K bitmap.

## Build

Rust 1.88 or newer and the Windows SDK resource compiler are required. On a Windows x64 developer prompt:

```powershell
cargo test --no-default-features
cargo build --release --no-default-features
```

The GitHub Actions workflow builds `x86_64-pc-windows-msvc`, runs the smoke tests, prints the exact stripped `.exe` size, and fails when the default release exceeds **5,000,000 bytes**. It also builds an Inno Setup installer and uploads both binaries as a workflow artifact. The release profile enables LTO, one codegen unit, `panic = "abort"`, stripping, and size optimization.

Optional codecs are excluded from that default size gate:

```powershell
cargo build --release --features avif  # AV1/AVIF decoder
cargo build --release --features heic  # pure-Rust HEIF/HEIC decoder
cargo build --release --features raw   # camera RAW decoder
```

Those features increase binary size; `raw` also includes the optional `rawloader` dependency (LGPL-2.1). None is enabled by the Windows installer or included in the default binary.

## Installer and default-app setup

Download `PhotoLite-Setup-x64.exe` from the **PhotoLite-Windows-x64** Actions artifact. The installer is per-user, registers PhotoLite as an Open With / Windows photo-viewer candidate for the default formats, creates shortcuts, and offers to open **Settings → Default apps**.

Windows 10 protects file associations with its `UserChoice` mechanism, so an installer cannot reliably or appropriately force itself to become the default viewer. To make PhotoLite your default, leave the installer’s Settings option selected and choose **PhotoLite Viewer** under **Photo viewer** in Windows Settings. The installer does not alter other default-app choices.

To build the installer locally, build the default release first, install Inno Setup 6, then run:

```powershell
& "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" installers\PhotoLite.iss
```

## Smoke tests

`cargo test` covers viewer navigation discovery and side-arrow hit-testing/layout, alpha compositing into the reusable BGRA buffer, bounded downsampling, corrupt-image handling, Unicode decoding and selection, and both entry and byte bounds of the LRU cache. The tests run in the Windows x64 workflow.
