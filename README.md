<p align="center">
  <img src="data/icons/hicolor/128x128/apps/io.github.juancri.Cubeta.png" width="128" height="128" alt="Cubeta logo">
</p>

<h1 align="center">Cubeta</h1>

<p align="center">
  A two-pane file browser for Amazon S3 and S3-compatible storage, built with
  Rust, GTK 4 and libadwaita.<br>
  By <a href="https://github.com/juancri">JC Olivares</a>.
</p>

![Cubeta: local files on the left, a bucket on the right and the transfer queue below](data/screenshots/main.png)

Your computer is on the left and the S3 connection on the right, as in classic
FTP clients. Double-click a file, or use the arrows between the panes, to copy
it to the folder open on the other side.

## Features

- **Connections** with an AWS CLI profile from `~/.aws` or access keys, with an
  optional region, a custom endpoint for S3-compatible services (MinIO,
  Cloudflare R2, …) and an optional fixed bucket. A connections manager adds,
  edits and removes them.
- **Transfers** of files and whole folders through a queue with progress,
  cancel and retry. Large files use multipart uploads. Each operation has a
  details window with its status, timings and a step-by-step log.
- **Files that already exist** are listed before transferring, each with its own
  choice: replace, skip, or resume a partial download.
- **Upload with options**: ACL, storage class, encryption (SSE-S3 or SSE-KMS),
  Content-Type, Cache-Control, Content-Disposition, metadata and tags.
- **File management** on both sides: new folder, rename, delete (local files go
  to the trash) and open local files. Buckets can be deleted too, emptied first,
  older versions included.
- **Columns** for size, date, type, permissions, owner, storage class and ETag,
  sortable and shown or hidden from the column header menu.
- **Keyboard friendly**: type to filter, multiple selection, an editable
  location with recent places, back and parent shortcuts, and Tab to switch
  panes.

| Files that already exist | Upload with options |
| --- | --- |
| ![The dialog listing files that already exist in the bucket](data/screenshots/conflicts.png) | ![The Upload With Options dialog](data/screenshots/upload-options.png) |

## Running

Requires Rust, GTK ≥ 4.12 and libadwaita ≥ 1.6.

```sh
cargo run --release
```

Connections are saved in `~/.config/cubeta/connections.json` (mode 0600).

## Shortcuts

| Keys | Action |
| --- | --- |
| Ctrl+U / Ctrl+D | Upload / download the selection |
| Ctrl+Shift+U | Upload with options |
| Ctrl+Shift+N | New folder |
| F2 | Rename |
| Delete | Delete (remote, buckets included) or move to trash (local) |
| Alt+Left | Go back |
| Alt+Up | Go to the parent folder (or the bucket list) |
| Ctrl+L | Edit the location |
| Ctrl+A | Select all |
| Tab | Switch between the panes |
| Double-click a queue item | Show its details and log |
| Type | Filter the list |
| Ctrl+H | Show hidden files |
| F5 / Ctrl+R | Reload both panes |
| Ctrl+N | New connection |
| Ctrl+W / Ctrl+Q | Close / quit |

## License

Copyright © 2026 JC Olivares.

Cubeta is free software: you can redistribute it and/or modify it under the
terms of the GNU General Public License as published by the Free Software
Foundation, either version 3 of the License, or (at your option) any later
version. See [LICENSE](LICENSE).
