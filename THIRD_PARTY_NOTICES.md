# Third-party notices

The Windows download (version 2.0 and later) contains the following third-party software:

- [yt-dlp](https://github.com/yt-dlp/yt-dlp) (`yt-dlp.exe`), distributed under The Unlicense. `yt-dlp-version.txt` in the download records the bundled version and its SHA-256 hash.
- [Tauri](https://tauri.app/) and the other Rust libraries compiled into `X Space Recorder.exe` and `x-space-recorder-cli.exe`, distributed under the MIT and/or Apache-2.0 licenses (a few use similarly permissive licenses such as BSD, ISC, Zlib or Unicode). `rust/Cargo.lock` in the source repository lists every library and version.

The window's page is displayed by Microsoft Edge WebView2, which is part of Windows and is not included in the download.

FFmpeg is not bundled in the download. The application's optional installation button asks Windows Package Manager (`winget`) to install `Gyan.FFmpeg`. FFmpeg and the selected Windows build remain subject to their own licenses.

Versions before 2.0 were built with Python and [PyInstaller](https://pyinstaller.org/), and bundled the Python and Tcl/Tk runtime components under their respective licenses.
