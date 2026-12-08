# Cubeta

A simple two-pane browser for Amazon S3 and S3-compatible storage, built with
Rust, GTK 4 and libadwaita.

- Local files on the left, the S3 connection on the right.
- Double-click a file to upload it (left → right) or download it (right → left)
  into the folder open on the other side. Double-click a folder to open it.
- A wizard adds connections using an AWS CLI profile from `~/.aws` or access
  keys, with an optional region and endpoint for S3-compatible services.

## Running

Requires GTK ≥ 4.12 and libadwaita ≥ 1.6.

```sh
cargo run
```

Connections are saved in `~/.config/cubeta/connections.json` (mode 0600).

## Shortcuts

| Keys | Action |
| --- | --- |
| Ctrl+N | New connection |
| Ctrl+H | Show hidden files |
| F5 / Ctrl+R | Reload both panes |
| Ctrl+W / Ctrl+Q | Close / quit |

## License

Cubeta is free software: you can redistribute it and/or modify it under the
terms of the GNU General Public License as published by the Free Software
Foundation, either version 3 of the License, or (at your option) any later
version. See [LICENSE](LICENSE).
