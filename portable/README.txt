YouTube Playlist Downloader — portable package
==============================================

This folder contains the application and its external tools.
Keep them together: the executable looks for yt-dlp and FFmpeg
in the same directory before falling back to PATH. It also prefers the
packaged Deno runtime for reliable YouTube JavaScript extraction.

Main files (must stay in the same folder)
-----------------------------------------
  auto_download_ytb_playlist[.exe]
  yt-dlp[.exe]
  ffmpeg[.exe]
  ffprobe[.exe]
  deno[.exe]

Windows
-------
  .\auto_download_ytb_playlist.exe

  CLI examples:
    .\auto_download_ytb_playlist.exe --help
    .\auto_download_ytb_playlist.exe "URL"
    .\auto_download_ytb_playlist.exe --format mp3 --quality 320k "URL"
    .\auto_download_ytb_playlist.exe --format mp4 --quality 1080p "URL_PLAYLIST"
    .\auto_download_ytb_playlist.exe --performance auto --jobs 4 "URL_PLAYLIST"

Linux
-----
  chmod +x auto_download_ytb_playlist yt-dlp ffmpeg ffprobe deno
  ./auto_download_ytb_playlist

  CLI examples:
    ./auto_download_ytb_playlist --help
    ./auto_download_ytb_playlist "URL"
    ./auto_download_ytb_playlist --format mp3 --quality 320k "URL"

macOS
-----
  chmod +x auto_download_ytb_playlist yt-dlp ffmpeg ffprobe deno
  ./auto_download_ytb_playlist

  This package is not signed or notarized yet. Gatekeeper may block the
  first launch. Allow the app from System Settings → Privacy & Security
  (or right-click → Open) for this bundle only.

  Do not disable Gatekeeper globally.

Formats and qualities
---------------------
  MP3 : 128k, 192k, 256k, 320k (default 320k)
  MP4 : 480p, 720p, 1080p, 1440p, 2160p, best (default 1080p)

Output directory
----------------
  Default: ./downloads (relative to the current working directory)
  Custom : --output "path"

  Playlist : <output>/<playlist title> [<id>]/
  Video    : <output>/<title> [<id>] [<quality>].mp3|.mp4
  Temp     : <output>/.tmp/ (cleaned after success)

Performance profiles
--------------------
  --performance auto|safe|balanced|fast
  Default: auto (detects logical CPU count)
  --jobs / --concurrent-fragments / --ffmpeg-threads override
  the profile individually.

System certificates
-------------------
  Uses the system certificate store instead of yt-dlp’s certifi bundle.
  May help with a local, corporate, or otherwise special TLS environment.

    auto_download_ytb_playlist --use-system-certs "URL"

  Only enable this option when needed. Behaviour can differ between a
  pip-based yt-dlp and a standalone yt-dlp binary.

Prerequisites
-------------
  Windows x86_64, Linux x86_64, macOS Intel (x86_64), or Apple Silicon
  (aarch64), matching the package you downloaded.
  No separate Rust / Python / FFmpeg install is required as long as
  yt-dlp, ffmpeg, ffprobe, and deno remain next to the main binary.

Updating yt-dlp
---------------
  Prefer the official standalone binary for your OS/arch (several MB),
  not a tiny pip launcher that depends on Python.
  Download: https://github.com/yt-dlp/yt-dlp/releases
  Replace the yt-dlp file in this folder, keeping the same name.

  Packaging scripts:
    scripts/build-portable.ps1          (Windows)
    scripts/build-portable-linux.sh     (Linux)
    scripts/build-portable-macos.sh     (macOS)

Basic diagnostics
-----------------
  1. Confirm yt-dlp, ffmpeg, ffprobe, and deno are present here.
  2. Run: auto_download_ytb_playlist --help
  3. At startup, check the “External tools” block (source: portable).
  4. On SSL errors, retry with --use-system-certs.
  5. Check disk space and write permissions on the output folder.

Legal notice
------------
  Respect copyright and YouTube’s terms of use for downloaded content.
  This tool is provided for technical use; you are responsible for how
  you use it.

Component licenses: see the licenses/ folder.
Third-party versions: see THIRD_PARTY_VERSIONS.txt when present.
