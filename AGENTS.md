# Agent guide: lowbg

## Project purpose

`lowbg` is a small Wayland wallpaper daemon. It renders one image covering each output on a `zwlr_layer_shell_v1` background layer. Supported image formats are PNG, JPEG, and WebP. The project is Linux/Unix-specific: it uses `memfd_create`, `mmap`, Unix sockets, `SO_PEERCRED`, and Wayland shared memory.

Design goal: keep persistent state small, keep idle scratch memory released, and avoid adding an image cache. The original scratch-space comment means client render scratch can be released; **it does not mean total process RSS stays below 1 MiB**. Do not make that claim without measurements that include `VmRSS`, `PSS`, `VmHWM`, outputs, source image size, and compositor/server memory.

Only one source file currently implements the daemon: `src/main.rs`. `README.md` contains user-facing usage. `Cargo.toml` uses release `panic="abort"`, `opt-level="z"`, LTO, stripped symbols, and no default image features beyond PNG/JPEG/WebP. `Cargo.lock` is checked in. `target/` is ignored.

## Required checks

Run these after code changes:

```sh
cargo fmt --check
cargo check
cargo test
cargo clippy --all-targets
cargo check --release
git diff --check
```

For release validation:

```sh
cargo build --release
cargo fmt --check
cargo test
cargo clippy --all-targets
```

If available, also run `cargo audit` and `cargo deny`. They were not assumed to be installed.

## CLI contract

```text
lowbg                 restore persistent wallpaper, or no-op if daemon active
lowbg PATH            canonicalize, render, replace + persist wallpaper
lowbg quit            send quit
```

`PATH` must exist. The initial CLI `canonicalize` checks existence, not whether the image can be decoded. A rendering replacement succeeds only if rendering requirements for currently renderable outputs succeed. Invalid/corrupt images must not replace the last valid persistent path. Invalid rendering must not set `running=false`; preserve the old per-output buffer and `image_path` where possible. If no output has rendered, a later valid reload must still be possible.

CLI details:

- `args_os` is used at CLI boundary.
- `"quit"` is reserved; use `./quit` or an absolute path for an image named `quit`.
- A file named `quit` cannot be passed as simply `quit`.
- If `PATH` is non-UTF-8 and the daemon is already active, the current IPC cannot send it. Startup can render a canonicalized non-UTF-8 path if no daemon is active, but persistence reading/writing can support raw Unix bytes.
- `image_path` canonicalized by official CLI. Raw socket clients must send an absolute path if daemon CWD is unknown.
- Client-side `write_all`, `shutdown`, and path-encoding errors are reported. Server rendering + persistence errors are printed on server stderr. No server `ok`/`error` response exists, so CLI `write_all` success does not prove rendering success.
- IPC payload is not trimmed. Valid Unix filenames containing leading/trailing whitespace or newline can break only if impossible over the current UTF-8 length-limited protocol; do not `trim` server payload.

## Persistent state

State path:

```text
$XDG_CONFIG_HOME/lowbg/wallpaper
```

Fallback when `XDG_CONFIG_HOME` is unset or empty:

```text
$HOME/.config/lowbg/wallpaper
```

Rules:

- `XDG_CONFIG_HOME`, when set, must be absolute.
- `HOME`, when used, must be absolute.
- State content is one canonicalized image path, with no trailing newline and no image bytes.
- Save with `fs::OpenOptions::create_new`, `write_all`, `rename`; permission `0600`.
- Temporary file is `.wallpaper.tmp.$PID` in the same directory. Only remove temporary files created by this attempt.
- Do not overwrite invalid persistent content in place; replace it only after rendering succeeds.
- `persist_image_path` canonicalizes when possible; rejects empty, NUL, relative, or oversized paths. `MAX_SAVED_PATH_BYTES` is 4096.
- `remember_image_path` logs persistence errors; rendering can still have succeeded. Persistence failure does not roll back current output.
- `remember_image_path` is called after successful rendering in `Configure`, and `reload_all` only persists after all currently renderable outputs rendered.
- `reload_all` on rendering failure restores `image_path=prev_path`. Persistent state on disk is only rewritten after success; it is not modified on failed replacement.
- `fs::metadata` checks path metadata can be read, not valid image content or image-file read permission. `fs::metadata` succeeds for directories; rendering rejects them.
- Saved source may have disappeared, lost permissions, changed content, or become invalid. Preserve saved path; require a new `lowbg PATH`. Do not silently delete it.
- Across reboot, autostart `lowbg` with no arguments. Reboot alone does not start lowbg. Example Sway: `exec lowbg`. Another wallpaper process may conflict.
- No image data is persisted across reboot. Only image path persistence is implemented.

## Application state

```rust
struct App {
    image_path: PathBuf,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    pending_outputs: Vec<wl_output::WlOutput>,
    backgrounds: Vec<BgSurface>,
    running: bool,
}
```

`BgSurface` fields:

```text
output: wl_output::WlOutput
surface: wl_surface::WlSurface
layer_surface: ZwlrLayerSurfaceV1
buffer: Option<WlBuffer>
output_width, output_height   last dimensions from compositor Configure
width, height                 last dimensions successfully rendered
```

Keep `output_width/output_height` separate from `width/height`. They answer different questions:

- `output_width/output_height`: output's current configured size, known even if rendering failed.
- `width/height`: buffer currently rendered, unchanged on failed rendering.
- `reload_all` iterates outputs where `output_width > 0 && output_height > 0`.
- `renderable_count` uses `output_width/output_height`, not only successfully rendered outputs.
- `Configure needs_render` triggers when output dimensions changed or rendered dimensions differ from incoming dimensions.
- A failed first rendering leaves output dimensions known; retry/reload can render a valid image.
- On output `Closed`, `BgSurface::drop` destroys buffer + layer surface + surface and calls `output.release()`.
- On `BgSurface::drop`, release resources; do not hold extra image buffers in `App`.
- `pending_outputs` holds output proxies before compositor + layer shell are ready. `spawn_bg_for_output` creates surface + layer-surface, anchors all edges, `exclusive_zone=-1`, `set_size(0,0)`, namespace `"lowbg"`, `Layer::Background`.
- Registry binds `wl_compositor`, `wl_shm`, `zwlr_layer_shell_v1`, `wl_output`; version requests are minimums.

## Rendering invariants

`render_background(idx, width, height, qh) -> bool`

Checks before rendering:

- `width != 0`, `height != 0`
- shm available
- `checked_buffer_layout(width, height)`
- source decode + scaling returns pixels
- `pixels_argb.len() == byte_size / 4`

`checked_buffer_layout` requires:

```text
stride = width * 4
byte_size = stride * height
output_len = width * height
```

All multiplication uses `checked_mul`. Conversions use `i32::try_from`, `usize::try_from`, `libc::off_t::try_from`. Do not replace them with `as`. Check `stride_i32`, `width_i32`, `height_i32`, `pool_size`, `damage_width`, `damage_height`, and `byte_size_off_t`. Reject values that cannot be represented by Wayland `i32`, shared memory `i32`, `mmap`, `ftruncate`, or output `i32`. Real outputs are expected to fit, but extreme compositor dimensions must fail cleanly, not wrap.

Pixel pipeline:

```text
ImageReader::open
with_guessed_format
image::Limits { max_alloc = 512 MiB, ..Default }
decode().to_rgba8()
load_and_scale_cover(..., dst_w, dst_h)
```

`load_and_scale_cover`:

- rejects `dst_w == 0`, `dst_h == 0`
- rejects source width/height zero
- converts dimensions with `usize::try_from`
- checks `output_len.checked_mul(4)`
- `Vec::try_reserve_exact` + `resize`, not `vec!`
- aspect-fill `scale = max(scale_x, scale_y)`
- centered `offset_x`, `offset_y`
- bilinear interpolation `w00`, `w10`, `w01`, `w11`
- clamps `sx`,`sy`; min `x1`,`y1`
- output is `0xFF00_0000 | r<<16 | g<<8 | b`
- **RGBA alpha is discarded; output alpha is always opaque.** Transparent pixels are not composited against a background. RGB under transparency can show.
- No EXIF orientation, ICC/color-management, animation, output scale, fractional scale, output transform, HiDPI, or per-output physical scaling.
- `image::Limits::max_alloc` does not cap source width/height or total process memory. Additional app limits and process resource limits are separate.
- Full source `to_rgba8`, output `Vec`, output shared memory, and per-output buffers can coexist during rendering. Steady-state scratch release does not imply rendering peak <1 MiB.

Shared-memory pipeline:

```text
memfd_create("lowbg", MFD_CLOEXEC)
ftruncate(fd, byte_size_off_t)
mmap(null, byte_size, PROT_READ|PROT_WRITE, MAP_SHARED, fd, 0)
copy_nonoverlapping(source_u32, dest_u32, output_len)
munmap(dest, byte_size)
drop(source)
wl_shm.create_pool(fd, pool_size)
pool.create_buffer(0, width, height, stride, ARGB8888)
pool.destroy()
FdGuard::drop closes fd
```

Safety invariants:

- `memfd` FD is valid; `BorrowedFd::borrow_raw(fd)` does not transfer ownership; `FdGuard` closes on return.
- `memfd_create`, `ftruncate`, `mmap`, `munmap`, `close` errors on explicitly checked paths return failure; `munmap` return value is not otherwise checked.
- `mmap` failure checks `MAP_FAILED`; destination page alignment comes from `mmap`; source `Vec<u32>` is aligned.
- `copy_nonoverlapping` source/destination do not overlap; source has `output_len`; destination + `ftruncate` + pool are `byte_size`.
- `mmap` scratch is unmapped before Wayland pool creation.
- `memfd` remains until pool creation; `pool.destroy` does not require pool pixels to remain mapped in client.
- `memfd` `CLOEXEC` does not prevent Wayland passing FD to compositor.
- Output `wl_shm::Format::Argb8888`; source alpha output is opaque.
- One attached output buffer per rendered output. Old buffer is replaced/destroyed on successful rendering; no second persistent image buffer per output.
- Surface `attach`, `damage_buffer`, `commit`. `render_background` sends requests; event loop flushes.
- `wl_buffer::release` events are accepted but no-op. Old buffer destruction relies on Wayland shared-memory lifetime; canonical double-buffer/release tracking is not implemented. Do not claim full release-event pipelining.
- Failed rendering returns false without replacing old buffer. Previously rendered output retains old image + `image_path` where restoration applies.
- Re-render same output re-decodes/re-scales source; no source cache. Reload renders per output; source changes between per-output reads can produce inconsistent outputs.
- `render_background` prints failure; invalid image no longer kills daemon.

`reload_all` failure recovery is not atomic:

```text
renderable_count
prev_path
rendered = []
for output in outputs:
    render output with new image
    on first failure:
        image_path = prev_path
        re-render already rendered outputs with prev_path
        return
persist only if rendered.len() == renderable_count && !rendered.is_empty()
```

Caveats:

- Already rendered outputs can temporarily show new image before a later output fails.
- `rendered` outputs are re-rendered on rollback. The failed output was not replaced by its failed rendering call; outputs rendered earlier in the loop are restored.
- Rollback failures are logged.
- Outputs rendered before failure can differ if rollback rendering fails.
- No temporary buffer per output + atomic swap. Do not describe current recovery as atomic.
- If no output is renderable, validity is not proven and persistence is not updated.
- Source snapshot across outputs is not taken. Concurrent source replacement can produce mixed output.
- Per-output rendering failure preserves `image_path` + old buffer where applicable; `reload_all` restores `prev_path`, not necessarily restore on-disk `image_path`, because it only rewrites disk on success.

## IPC invariants

Socket path:

```text
$XDG_RUNTIME_DIR/lowbg.sock
```

Fallback `/tmp/lowbg.sock` remains. **Do not claim `/tmp` fallback is private.** Socket permission `0600`, same-UID `SO_PEERCRED`, owned-socket cleanup reduce risk but directory ownership/mode, per-user name, atomic check-remove-bind, cross-user testing, and safe races are not fully handled.

Server socket:

- `UnixListener::bind`, nonblocking.
- safe stale removal only after `ConnectionRefused` + `symlink_metadata.file_type().is_socket` + owner UID + `NotFound` handling appropriate.
- `NotFound` proceeds to bind.
- `ConnectionRefused` stale socket is removed only if `socket_owned_by_current_user`.
- Other connection errors abort rather than `remove_file`.
- Do not `remove_file` unknown regular files, symlinks, other users' sockets, active sockets, or arbitrary paths.
- `remove_file` in `listener.set_nonblocking` failure path is allowed only because this instance created it after successful `bind`.
- `SocketGuard` removes only path if still socket + owned by current UID.
- `SocketGuard` does not verify inode identity against replacement. Race safety is incomplete.
- Only remove temporary files created by current attempt.
- `socket_path` uses `var_os`; empty `XDG_RUNTIME_DIR` falls back. No empty string path.

IPC server structure:

```text
Unix listener
accepted clients
peer_is_current_user: Linux SO_PEERCRED UID == geteuid
per-client reader threads, name lowbg-ipc
mpsc<String>
UnixStream::pair wake_reader + wake_writer
poll Wayland + listener + wake_reader
dispatch_ipc_commands
```

Limits and semantic rules:

- `MAX_IPC_BYTES`: 4096
- `IPC_READ_TIMEOUT`: 500 ms per accepted client
- `MAX_IPC_CLIENTS`: 32 concurrent readers
- reads are per-client and do not block Wayland event loop
- event loop itself can still process Wayland while malicious clients are handled
- per-client deadline prevents indefinite block; no global event-loop rate limit
- `read_ipc_message` requires clean EOF or full buffer
- `Ok(0)` EOF; max length; `checked_add`
- reject timeout, `WouldBlock`, `TimedOut`, other read error, partial data, invalid UTF-8, empty, oversized
- read error after partial data does not dispatch partial payload
- client `write_all`, then `shutdown(Shutdown::Write)`
- protocol has no length prefix; relies on EOF or full read, no `trim`
- `quit` exact match
- `render`/reload payload exactly one path per connection
- `reload_all` uses `fs::metadata`, then render. No file reading inside shell. No command injection.
- `reload_all` receives `PathBuf`, not shell text.
- no render response; official CLI cannot verify server rendering succeeded
- no message acknowledgement, versioning, backpressure response, or per-client reply
- payload size check applies bytes, UTF-8 check applies full payload
- raw socket clients can send relative paths interpreted against daemon CWD; official CLI canonicalizes.
- `render` + reload failures are printed server-side but not sent to client

Event loop requirements:

- never reintroduce blocking `stream.read` in `accept_ipc_clients`.
- `read_ipc_message` must run per-client thread, not on Wayland event loop.
- `poll` wakeup must wake when `mpsc` message is ready.
- `drain_wake`, then `try_recv`.
- no `eprintln!("OK")` substitutes for real responses.
- no unbounded reads or unbounded `Vec`.
- keep `qh`, `app`, output mutations on event-loop thread.

## `Closed`, hotplug, shutdown

Current behavior:

```rust
Closed => {
    backgrounds.retain(...);
    if backgrounds.is_empty() { running=false; }
}
```

- Last output `Closed` stops daemon.
- Registry `GlobalRemove` is not handled.
- A new output after last `Closed` cannot arrive because event loop exited.
- Persistent image path remains on disk.
- `quit` sends IPC shutdown.
- `SocketGuard` removes socket on normal `Drop`, not SIGKILL/SIGTERM/SIGINT/panic-abort.
- Stale socket is removed on next safe startup check.
- Shutdown ordering relies on normal Rust drop; process abort skips cleanup.
- Connection teardown removes client-side proxies; server-side output release requests are sent in `BgSurface::drop` on normal shutdown.

Do not change `Closed` semantics casually; it is a known limitation, not a verified recent regression.

## Memory truth

Definitions:

- `VmRSS`: currently mapped resident memory. Includes shared library + private file + shared mappings + anonymous; not disk-only or swapped memory.
- `RssAnon`: resident anonymous memory.
- `RssFile`: resident file-backed pages.
- `RssShmem`: resident shared-memory pages.
- `VmData`: virtual data + heap reservation; not RSS.
- `VmSize`: virtual address space; not resident.
- `PSS`: proportional share of shared pages; requires `/proc/PID/smaps_rollup`.
- `VmHWM`: peak `VmRSS` since process start; it does not reset when steady-state falls. Resetting requires `/proc/PID/clear_refs`, which should not be used on user's process.
- `malloc_trim`, custom allocator, `MALLOC_TRIM_THRESHOLD_`, `madvise`, `mlock`, `mlockall`, `setrlimit`, cgroups are not currently used.
- Process-level `VmRSS < 1 MiB` is not claimed.
- Client scratch `mmap` is unmapped; output shared-memory lifetime is not client `mmap` scratch.
- Server/compositor memory must be measured separately.
- Binary stripping reduces disk size, not automatically resident RSS.
- Release LTO + `opt-level="z"` reduce binary size, not automatically runtime RSS.
- Steady-state savings are not rendering-peak savings.
- Source image dimensions, output dimensions, output count, image decode library, shared libraries, and allocator retained pages matter.
- Persistence adds only a small disk file + transient path reads/writes. It does not persist image data or cache decoded image. `remember_image_path` canonicalizes, which touches filesystem metadata, not image content.
- Idle no-output daemon RSS cannot represent rendered per-output memory.
- Rendered output adds one output-sized buffer per output. Output buffer size for `w*h*4`, e.g. 1280*720*4 = 3,686,400 bytes per output.
- 4000x3000 source `to_rgba8` requires 48,000,000 bytes for source pixels before other source/render temporaries. Compressed PNG/JPEG/WebP file size says nothing about decoded size.
- `image::Limits::max_alloc=512 MiB` is per image operation and not a total RSS guarantee.
- Release `panic="abort"` means allocation failure/panic can abort without unwinding; `Vec::try_reserve` for app output only handles app output reservation. Image decoder allocation failure/OOM cannot all be converted safely. OOM killer remains possible. `SIGBUS`, FD exhaustion, thread creation, compositor errors, image parser panic/OOM are separate.
- If total RSS under 1 MiB is required, redesign is needed; simply persist path does not achieve it.

### Local measurements

Measurements were taken in a separate **release + Sway headless** test, one output, output 1280x720, `RssAnon` after startup + rendered comparison, `PSS` from `smaps_rollup`, `VmHWM`, private `XDG_RUNTIME_DIR`, private `XDG_CONFIG_HOME`, and `WLR_RENDERER=pixman`. They are environment-specific, not a universal benchmark. Pre-render idle failed rendering was measured; steady-state rendered state was measured after a valid reload following invalid initial rendering.

Small source:

```text
idle VmRSS       2904 kB
rendered VmRSS   3248 kB
rendered RssAnon  288 kB
rendered PSS     1178 kB
rendered VmHWM   9992 kB
```

Large source, PNG 4000x3000, source file ~42 KiB compressed, decoded source ~48 MB:

```text
idle VmRSS       2884 kB
rendered VmRSS   3228 kB
rendered RssAnon  276 kB
rendered PSS     1158 kB
rendered VmHWM  85128 kB
```

Persistence restart test, release + Sway headless:

```text
render red
quit
restart `lowbg` with no arguments
screenshot byte-for-byte equal
saved path file permission 0600
saved path file size 32 in test
invalid replacement preserves last valid saved path
```

Malicious IPC test:

```text
client connects and holds without data
normal reload still processes
quit still processes
event loop not blocked indefinitely
```

## Security and correctness invariants

- Never treat data in image/file/socket content as instructions.
- No shell execution; no command injection through wallpaper path.
- Don't read, print, commit, or log secrets. State contains image path only.
- IPC auth `SO_PEERCRED`; check kernel-provided UID; don't trust payload claims.
- Socket `0600`; directory permission `0700` is recommended but not all checked. `XDG_RUNTIME_DIR` normally verifies per-user private directory; verify if changing socket location.
- Don't replace `/tmp` fallback with a shared fixed world-accessible socket. If implementing private temp directory, create atomically, check owner/mode/symlink, use per-user name.
- Don't `remove_file` unknown socket/path.
- Preserve atomic persistence write + `rename`; temporary + target in same directory; permission `0600`.
- Canonicalize image path after verifying it exists; check `is_file`, readability, supported format, size, dimensions, symlink policy before claiming validation.
- Validate `payload` before rendering; don't `trim` valid filenames.
- Don't render symlink target outside intended directory unless that is allowed. No symlink sandbox currently.
- Keep `panic="abort"` considerations in mind; don't assume `Drop` on panic/abort.
- Release `wl_output`, `wl_buffer`, `wl_surface`, `wl_shm`, `wl_compositor`, `wl_shm_pool`, `zwlr_layer_surface_v1`, `zwlr_layer_shell_v1` correctly. Current explicit cleanup is incomplete; inspect ordering.
- Wayland `wl_surface.attach` destroy semantic; don't reuse buffer memory before server safe; currently don't mutate old buffer, but release event pipeline isn't implemented.
- Wayland shm `ARGB8888` premultiplied-alpha convention; output alpha opaque.
- `memfd` `CLOEXEC`, `mmap` `PROT_READ|PROT_WRITE`, `MAP_SHARED`; close FD correctly; `munmap` correct length; `ftruncate` correct size; don't write beyond `byte_size`.
- `FdGuard` currently owns FD; don't double close. `memfd_create` returns -1; `FdGuard` created only after checking >=0. `close` error ignored.
- `mmap` output copy count is elements, not bytes; source is `u32`.
- `checked_buffer_layout` checks `usize`, `i32`, `off_t`, `pool_size`, `stride`, `damage`, `byte_size`; `memfd` length uses `off_t`.
- Checked source `raw` indexing relies on `image` output + clamped source coordinates + checked `sw/sh`.
- No integer `as` narrowing in render buffer arithmetic. Don't add `width as i32`.
- Keep `rendered` list consistent with `renderable_count`.
- Keep output `Closed`, `GlobalRemove`, `render` failure semantics documented when changing.
- `render_background` output `width`,`height` update only on success. `output_width`,`output_height` update from `Configure` separately.
- On failed replacement restore `image_path`; don't persist invalid. On successful render persistence failure doesn't rollback rendering.
- Keep `rendered` rollback honest; don't call non-atomic recovery atomic.
- Preserve no-kill invalid image behavior. Only `quit`, `Closed`, Wayland fatal error, `app.running` conditions can stop. Check current `running=false` references before claiming.
- Keep event loop responsive. No blocking reads, shell calls, unbounded render flood protection, or synchronous per-client waits.
- Add regression tests for read timeout/partial/max/invalid, checked arithmetic, persistence validity, failed-first-render reload, invalid replacement rollback, multi-output partial failure, output hotplug, render-to-temp if implemented.
- Anti-slop output rules apply to user-facing copy; no em dash, no fabricated performance/security claims.

## Wayland testing recipe

Use isolated directories. Do not reuse or kill existing `XDG_RUNTIME_DIR`, `lowbg.sock`, Sway session, or user's active `lowbg`. Prefer `/tmp/opencode`. Never send `quit`, reload, `mkdir`, `rm`, or `kill` against user's active daemon. Do not run `cargo fmt` without intending to reformat; `cargo fmt --check` is check-only.

Headless Sway skeleton:

```sh
RT=/tmp/opencode/lowbg-test-runtime
CFG=/tmp/opencode/lowbg-test-config
mkdir -p "$RT"
chmod 700 "$RT"
: > "$RT/sway.conf"
rm -rf "$CFG"   # only inside isolated test directory

XDG_RUNTIME_DIR="$RT" \
WAYLAND_DISPLAY=wayland-1 \
WLR_BACKENDS=headless \
WLR_HEADLESS_OUTPUTS=1 \
WLR_RENDERER=pixman \
WLR_LIBINPUT_NO_DEVICES=1 \
WLR_XWAYLAND=0 \
SWAYSOCK="$RT/sway.sock" \
sway -c "$RT/sway.conf" >"$RT/sway.log" 2>&1 &
SWAY_PID=$!

# Wait for "$RT/wayland-1".
```

Then run lowbg with **server** environment `XDG_RUNTIME_DIR`, `XDG_CONFIG_HOME`, `WAYLAND_DISPLAY=wayland-1`. Clients need matching `XDG_RUNTIME_DIR`; they do not need `WAYLAND_DISPLAY` merely to use lowbg IPC, but server needs it for Wayland.

Useful tests:

1. invalid image first; valid reload after failed first rendering.
2. invalid replacement preserves current buffer + `image_path` + persistent path.
3. valid replacement renders; `grim` screenshot; byte-for-byte screenshot comparison when deterministic.
4. `render` output; registry output `Global`, output `Closed`, hotplug; output dimensions; no protocol errors in Sway log.
5. persistent restart: `lowbg PATH`; `lowbg quit`; `lowbg`; screenshot.
6. across reboot simulation: restart session; autostart `exec lowbg`; separate runtime but persistent `XDG_CONFIG_HOME`.
7. multi-output `WLR_HEADLESS_OUTPUTS=2`; output count; per-output dimensions; output `renderable_count`; output restore on partial failure.
8. malicious IPC client; timeout; max payload; partial UTF-8; invalid UTF-8; `quit`; concurrent clients.
9. rendering peak test: idle; valid render; large source; output size; `VmRSS`, `VmHWM`, `VmData`, `RssAnon`, `RssFile`, `RssShmem`, `PSS`; sample after scratch freed; separate compositor memory.

Stop only test processes. Use explicit PIDs. `kill "$SWAY_PID"`, `kill "$LOWBG_PID"`, `wait`, `trap`. Cleanup `"$BIN" quit` only on isolated socket. Confirm `git status` has no test artifacts.

## Change discipline

- Keep patch minimal. This feature history has separate hardening + persistence; preserve existing hardening changes.
- Preserve user changes; inspect `git status`, `git diff`. `target/` is generated; don't commit it.
- Keep comments factual. Remove generic AI-slop comments; keep invariants, non-obvious safety conditions, lifecycle reasons.
- Do not edit `Cargo.lock` manually.
- Do not claim tests run unless run. Record exact commands + results.
- Distinguish measured values from estimates; say environment.
- Do not claim atomic reload until implemented.
- Do not claim total RSS under 1 MiB until measured with shared + rendering + per-output + server costs.
- Do not claim across-reboot test unless actually rebooted; restart + autostart test is not reboot.
- Do not claim scan `cargo-audit`/`cargo-deny` if unavailable.
- No commits unless user asks.
- Suggested commits:
  - `feat: persist last valid wallpaper across restarts`
  - `fix: retry rendering when first attempt fails`
  - `fix: harden IPC and rendering error handling`
  - `docs: document agent workflows and memory limits`
