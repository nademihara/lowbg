# lowbg

A simplified background/wallpaper displayer for Wayland compositors that support `zwlr_layer_shell_v1`. Supported formats are PNG, JPEG, and WebP.

## Usage

```sh
lowbg /path/ke/wallpaper.png   # select + apply wallpaper
lowbg /path/ke/wallpaper.jpg   # change + apply wallpaper
lowbg                          # recovery the latest wallpaper
lowbg quit                     # stop the daemon
```

Image paths are canonicalized. A successful rendering saves only the absolute image path, not image data. Replacement requires rendering to succeed; an invalid image does not replace the last saved valid path.

Persistent state is a small atomic file:

```text
$XDG_CONFIG_HOME/lowbg/wallpaper
# atau, jika XDG_CONFIG_HOME kosong/tidak diset:
$HOME/.config/lowbg/wallpaper
```

The file uses mode `0600`. No image cache is kept in RAM. Client mappings used for scaling are unmapped, temporary source/render buffers are released, and one `wl_shm` output buffer per output remains attached. Persistence does not add a guarantee that total process RSS stays below 1 MiB; actual RSS depends on shared libraries, output size, rendering, and compositor behavior.

## Restore after reboot

Run `lowbg` without arguments at session startup, for example in Sway:

```text
exec lowbg
```

A reboot alone does not start lowbg. The saved image must still exist and be readable; if its path is no longer valid, run `lowbg /path/to/new-image`.
