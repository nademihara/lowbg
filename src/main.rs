use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{Duration, Instant};

use image::ImageReader;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

struct SocketGuard(PathBuf);

impl Drop for SocketGuard {
    fn drop(&mut self) {
        remove_owned_socket(&self.0);
    }
}

fn socket_owned_by_current_user(path: &Path) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    metadata.file_type().is_socket() && metadata.uid() == unsafe { libc::geteuid() }
}

fn remove_owned_socket(path: &Path) {
    if socket_owned_by_current_user(path) {
        let _ = fs::remove_file(path);
    }
}

struct FdGuard(libc::c_int);

impl Drop for FdGuard {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe { libc::close(self.0) };
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BufferLayout {
    byte_size: usize,
    stride_i32: i32,
    width_i32: i32,
    height_i32: i32,
    pool_size: i32,
    damage_width: i32,
    damage_height: i32,
    byte_size_off_t: libc::off_t,
}

fn checked_buffer_layout(width: u32, height: u32) -> Option<BufferLayout> {
    let width_usize = usize::try_from(width).ok()?;
    let height_usize = usize::try_from(height).ok()?;
    let stride = width_usize.checked_mul(4)?;
    let byte_size = stride.checked_mul(height_usize)?;

    Some(BufferLayout {
        byte_size,
        stride_i32: i32::try_from(stride).ok()?,
        width_i32: i32::try_from(width).ok()?,
        height_i32: i32::try_from(height).ok()?,
        pool_size: i32::try_from(byte_size).ok()?,
        damage_width: i32::try_from(width).ok()?,
        damage_height: i32::try_from(height).ok()?,
        byte_size_off_t: libc::off_t::try_from(byte_size).ok()?,
    })
}

struct BgSurface {
    output: wl_output::WlOutput,
    surface: wl_surface::WlSurface,
    layer_surface: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    buffer: Option<wl_buffer::WlBuffer>,
    output_width: u32,
    output_height: u32,
    width: u32,
    height: u32,
}

impl Drop for BgSurface {
    fn drop(&mut self) {
        if let Some(buf) = self.buffer.take() {
            buf.destroy();
        }
        self.layer_surface.destroy();
        self.surface.destroy();
        if self.output.version() >= 3 {
            self.output.release();
        }
    }
}

struct App {
    image_path: PathBuf,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    pending_outputs: Vec<wl_output::WlOutput>,
    backgrounds: Vec<BgSurface>,
    running: bool,
}

impl App {
    fn new(image_path: PathBuf) -> Self {
        Self {
            image_path,
            compositor: None,
            shm: None,
            layer_shell: None,
            pending_outputs: Vec::new(),
            backgrounds: Vec::new(),
            running: true,
        }
    }

    fn spawn_bg_for_output(&mut self, output: wl_output::WlOutput, qh: &QueueHandle<Self>) {
        let (Some(compositor), Some(layer_shell)) = (&self.compositor, &self.layer_shell) else {
            self.pending_outputs.push(output);
            return;
        };

        let surface = compositor.create_surface(qh, ());
        let layer_surface = layer_shell.get_layer_surface(
            &surface,
            Some(&output),
            zwlr_layer_shell_v1::Layer::Background,
            "lowbg".into(),
            qh,
            (),
        );

        use zwlr_layer_surface_v1::Anchor;
        layer_surface.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_size(0, 0);
        surface.commit();

        self.backgrounds.push(BgSurface {
            output,
            surface,
            layer_surface,
            buffer: None,
            output_width: 0,
            output_height: 0,
            width: 0,
            height: 0,
        });
    }

    fn flush_pending_outputs(&mut self, qh: &QueueHandle<Self>) {
        let outputs = std::mem::take(&mut self.pending_outputs);
        for out in outputs {
            self.spawn_bg_for_output(out, qh);
        }
    }

    fn render_background(
        &mut self,
        idx: usize,
        width: u32,
        height: u32,
        qh: &QueueHandle<Self>,
    ) -> bool {
        let Some(shm) = &self.shm else {
            eprintln!("lowbg: wl_shm belum tersedia");
            return false;
        };
        if width == 0 || height == 0 {
            eprintln!("lowbg: dimensi output tidak valid: {width}x{height}");
            return false;
        }

        let Some(layout) = checked_buffer_layout(width, height) else {
            eprintln!("lowbg: ukuran buffer output terlalu besar atau overflow: {width}x{height}");
            return false;
        };

        let Some(pixels_argb) = load_and_scale_cover(&self.image_path, width, height) else {
            eprintln!(
                "lowbg: gagal decode/scale image '{}'",
                self.image_path.display()
            );
            return false;
        };
        if pixels_argb.len() != layout.byte_size / 4 {
            eprintln!("lowbg: panjang pixel tidak sesuai ukuran buffer");
            return false;
        }

        let raw_fd = unsafe { libc::memfd_create(c"lowbg".as_ptr(), libc::MFD_CLOEXEC) };
        if raw_fd < 0 {
            eprintln!("lowbg: memfd_create gagal");
            return false;
        }
        let fd = FdGuard(raw_fd);
        if unsafe { libc::ftruncate(fd.0, layout.byte_size_off_t) } < 0 {
            eprintln!("lowbg: ftruncate gagal");
            return false;
        }

        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                layout.byte_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.0,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            eprintln!("lowbg: mmap gagal");
            return false;
        }

        unsafe {
            ptr::copy_nonoverlapping(pixels_argb.as_ptr(), ptr.cast::<u32>(), pixels_argb.len());
            // Lepas mapping klien segera setelah salin piksel ke memfd.
            libc::munmap(ptr, layout.byte_size);
        }
        drop(pixels_argb);

        let borrowed_fd = unsafe { BorrowedFd::borrow_raw(fd.0) };
        let pool = shm.create_pool(borrowed_fd, layout.pool_size, qh, ());
        let buffer = pool.create_buffer(
            0,
            layout.width_i32,
            layout.height_i32,
            layout.stride_i32,
            wl_shm::Format::Argb8888,
            qh,
            (),
        );
        pool.destroy();

        let bg = &mut self.backgrounds[idx];
        if let Some(old) = bg.buffer.replace(buffer) {
            old.destroy();
        }
        bg.width = width;
        bg.height = height;

        bg.surface.attach(bg.buffer.as_ref(), 0, 0);
        bg.surface
            .damage_buffer(0, 0, layout.damage_width, layout.damage_height);
        bg.surface.commit();
        true
    }

    fn reload_all(&mut self, new_path: PathBuf, qh: &QueueHandle<Self>) {
        if let Err(error) = fs::metadata(&new_path) {
            eprintln!(
                "lowbg: file tidak dapat diakses '{}': {error}",
                new_path.display()
            );
            return;
        }

        let renderable_count = self
            .backgrounds
            .iter()
            .filter(|bg| bg.output_width > 0 && bg.output_height > 0)
            .count();
        let prev_path = std::mem::replace(&mut self.image_path, new_path);
        let mut rendered = Vec::new();

        for i in 0..self.backgrounds.len() {
            let w = self.backgrounds[i].output_width;
            let h = self.backgrounds[i].output_height;
            if w == 0 || h == 0 {
                continue;
            }

            if self.render_background(i, w, h, qh) {
                rendered.push(i);
                continue;
            }

            eprintln!("lowbg: reload dibatalkan; memulihkan wallpaper lama");
            self.image_path = prev_path;

            // Replacement dilakukan per output. Render ulang output yang sudah
            // berhasil agar satu kegagalan tidak meninggalkan state tercampur.
            for rendered_idx in rendered {
                let w = self.backgrounds[rendered_idx].output_width;
                let h = self.backgrounds[rendered_idx].output_height;
                if !self.render_background(rendered_idx, w, h, qh) {
                    eprintln!("lowbg: rollback output {rendered_idx} gagal");
                }
            }
            return;
        }

        if rendered.len() == renderable_count && !rendered.is_empty() {
            remember_image_path(&self.image_path);
        }
    }
}

fn socket_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir).join("lowbg.sock");
    }

    PathBuf::from("/tmp/lowbg.sock")
}

const MAX_SAVED_PATH_BYTES: usize = 4096;

fn wallpaper_state_path() -> Option<PathBuf> {
    let config_home = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(dir) if !dir.is_empty() => {
            let dir = PathBuf::from(dir);
            if !dir.is_absolute() {
                return None;
            }
            dir
        }
        _ => {
            let home = PathBuf::from(std::env::var_os("HOME")?);
            if !home.is_absolute() {
                return None;
            }
            home.join(".config")
        }
    };

    Some(config_home.join("lowbg").join("wallpaper"))
}

fn saved_image_path_from(state_path: &Path) -> Option<PathBuf> {
    let mut payload = Vec::new();
    let mut reader = fs::File::open(state_path)
        .ok()?
        .take(u64::try_from(MAX_SAVED_PATH_BYTES + 1).ok()?);
    reader.read_to_end(&mut payload).ok()?;

    if payload.is_empty() || payload.len() > MAX_SAVED_PATH_BYTES || payload.contains(&0) {
        return None;
    }

    let image_path = PathBuf::from(OsString::from_vec(payload));
    if !image_path.is_absolute() {
        return None;
    }
    Some(image_path)
}

fn saved_image_path() -> Option<PathBuf> {
    saved_image_path_from(&wallpaper_state_path()?)
}

type PersistError = (&'static str, Option<std::io::Error>);

fn persist_image_path_to(image_path: &Path, state_path: &Path) -> Result<(), PersistError> {
    let image_path = fs::canonicalize(image_path).unwrap_or_else(|_| image_path.to_path_buf());
    let payload = image_path.as_os_str().as_bytes();
    if payload.is_empty()
        || payload.len() > MAX_SAVED_PATH_BYTES
        || payload.contains(&0)
        || !image_path.is_absolute()
    {
        return Err(("path wallpaper tidak valid untuk disimpan", None));
    }

    let parent = state_path
        .parent()
        .ok_or(("directory konfigurasi tidak valid", None))?;
    fs::create_dir_all(parent)
        .map_err(|error| ("gagal membuat directory konfigurasi", Some(error)))?;

    let temp_path = parent.join(format!(".wallpaper.tmp.{}", std::process::id()));
    let mut created_temp = false;
    let write_result = (|| -> Result<(), PersistError> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp_path)
            .map_err(|error| ("gagal membuat temporary file", Some(error)))?;
        created_temp = true;
        let _ = fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600));
        file.write_all(payload)
            .map_err(|error| ("gagal menulis pilihan wallpaper", Some(error)))?;
        drop(file);
        fs::rename(&temp_path, state_path)
            .map_err(|error| ("gagal mengganti pilihan wallpaper", Some(error)))?;
        created_temp = false;
        Ok(())
    })();

    if write_result.is_err() && created_temp {
        let _ = fs::remove_file(&temp_path); // Hanya temporary file milik attempt ini.
    }
    write_result
}

fn persist_image_path(image_path: &Path) -> Result<(), PersistError> {
    let state_path = wallpaper_state_path().ok_or((
        "XDG_CONFIG_HOME/HOME tidak valid; pilihan wallpaper tidak dapat disimpan",
        None,
    ))?;
    persist_image_path_to(image_path, &state_path)
}

fn remember_image_path(image_path: &Path) {
    match persist_image_path(image_path) {
        Ok(()) => {}
        Err((msg, Some(error))) => eprintln!("lowbg: {msg}: {error}"),
        Err((msg, None)) => eprintln!("lowbg: {msg}"),
    }
}

const MAX_IPC_BYTES: usize = 4096;
const IPC_READ_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_IPC_CLIENTS: usize = 32;

struct IpcClient {
    stream: UnixStream,
    deadline: Instant,
    payload: Vec<u8>,
}

enum ClientReadStatus {
    Pending,
    Complete(String),
    ClosedInvalid,
}

impl IpcClient {
    fn new(stream: UnixStream, timeout: Duration) -> Option<Self> {
        stream.set_nonblocking(true).ok()?;
        Some(Self {
            stream,
            deadline: Instant::now() + timeout,
            payload: Vec::new(),
        })
    }

    fn poll_read(&mut self, now: Instant) -> ClientReadStatus {
        if now >= self.deadline {
            return ClientReadStatus::ClosedInvalid;
        }

        let mut chunk = [0u8; 1024];
        loop {
            let read_cap = MAX_IPC_BYTES
                .saturating_add(1)
                .saturating_sub(self.payload.len())
                .min(chunk.len());
            if read_cap == 0 {
                return ClientReadStatus::ClosedInvalid;
            }

            match self.stream.read(&mut chunk[..read_cap]) {
                Ok(0) => {
                    if self.payload.is_empty() {
                        return ClientReadStatus::ClosedInvalid;
                    }
                    let payload = std::mem::take(&mut self.payload);
                    return match String::from_utf8(payload) {
                        Ok(msg) => ClientReadStatus::Complete(msg),
                        Err(_) => ClientReadStatus::ClosedInvalid,
                    };
                }
                Ok(n) => {
                    let Some(new_len) = self.payload.len().checked_add(n) else {
                        return ClientReadStatus::ClosedInvalid;
                    };
                    if new_len > MAX_IPC_BYTES {
                        return ClientReadStatus::ClosedInvalid;
                    }
                    self.payload.extend_from_slice(&chunk[..n]);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    return if Instant::now() >= self.deadline {
                        ClientReadStatus::ClosedInvalid
                    } else {
                        ClientReadStatus::Pending
                    };
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return ClientReadStatus::ClosedInvalid,
            }
        }
    }
}

fn peer_is_current_user(stream: &UnixStream) -> bool {
    // Linux SO_PEERCRED: verifikasi UID peer dari kernel daripada mempercayai payload.
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut credentials_len = match libc::socklen_t::try_from(std::mem::size_of::<libc::ucred>()) {
        Ok(len) => len,
        Err(_) => return false,
    };
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast::<libc::c_void>(),
            &raw mut credentials_len,
        )
    };
    result == 0 && credentials.uid == unsafe { libc::geteuid() }
}

fn accept_ipc_clients(listener: &UnixListener, clients: &mut Vec<IpcClient>) {
    while let Ok((stream, _)) = listener.accept() {
        if !peer_is_current_user(&stream) || clients.len() >= MAX_IPC_CLIENTS {
            continue;
        }
        if let Some(client) = IpcClient::new(stream, IPC_READ_TIMEOUT) {
            clients.push(client);
        }
    }
}

/// Decode gambar dan lakukan aspect-fill (cover) scaling dengan bilinear interpolation
fn load_and_scale_cover(path: &Path, dst_w: u32, dst_h: u32) -> Option<Vec<u32>> {
    if dst_w == 0 || dst_h == 0 {
        return None;
    }

    let mut reader = ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    // Batas keras terhadap allocation/decompression bomb; sistem tetap perlu
    // resource limit karena sebagian decoder memiliki biaya intermediate.
    limits.max_alloc = Some(512 * 1024 * 1024);
    reader.limits(limits);

    let img = reader.decode().ok()?.to_rgba8();

    let (src_w, src_h) = img.dimensions();
    if src_w == 0 || src_h == 0 {
        return None;
    }

    let raw = img.as_raw();
    let dw = usize::try_from(dst_w).ok()?;
    let dh = usize::try_from(dst_h).ok()?;
    let sw = usize::try_from(src_w).ok()?;
    let sh = usize::try_from(src_h).ok()?;
    let output_len = dw.checked_mul(dh)?;
    output_len.checked_mul(4)?;

    let scale_x = (dst_w as f32) / (src_w as f32);
    let scale_y = (dst_h as f32) / (src_h as f32);
    let scale = scale_x.max(scale_y);

    let offset_x = ((src_w as f32) * scale - (dst_w as f32)) * 0.5;
    let offset_y = ((src_h as f32) * scale - (dst_h as f32)) * 0.5;
    let inv_scale = 1.0 / scale;

    let mut out = Vec::new();
    out.try_reserve_exact(output_len).ok()?;
    out.resize(output_len, 0);

    for dy in 0..dh {
        let sy = ((dy as f32 + 0.5 + offset_y) * inv_scale - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = sy - (y0 as f32);
        let inv_fy = 1.0 - fy;

        let row0 = y0 * sw * 4;
        let row1 = y1 * sw * 4;
        let out_row = dy * dw;

        for dx in 0..dw {
            let sx = ((dx as f32 + 0.5 + offset_x) * inv_scale - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let fx = sx - (x0 as f32);
            let inv_fx = 1.0 - fx;

            let w00 = inv_fx * inv_fy;
            let w10 = fx * inv_fy;
            let w01 = inv_fx * fy;
            let w11 = fx * fy;

            let i00 = row0 + x0 * 4;
            let i10 = row0 + x1 * 4;
            let i01 = row1 + x0 * 4;
            let i11 = row1 + x1 * 4;

            let r = (raw[i00] as f32 * w00
                + raw[i10] as f32 * w10
                + raw[i01] as f32 * w01
                + raw[i11] as f32 * w11) as u32;
            let g = (raw[i00 + 1] as f32 * w00
                + raw[i10 + 1] as f32 * w10
                + raw[i01 + 1] as f32 * w01
                + raw[i11 + 1] as f32 * w11) as u32;
            let b = (raw[i00 + 2] as f32 * w00
                + raw[i10 + 2] as f32 * w10
                + raw[i01 + 2] as f32 * w01
                + raw[i11 + 2] as f32 * w11) as u32;

            out[out_row + dx] = 0xFF00_0000 | (r << 16) | (g << 8) | b;
        }
    }

    Some(out)
}

// --- Wayland Dispatch ---

impl Dispatch<wl_registry::WlRegistry, ()> for App {
    fn event(
        state: &mut Self,
        reg: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(reg.bind(name, version.min(4), qh, ()));
                    state.flush_pending_outputs(qh);
                }
                "wl_shm" => {
                    state.shm = Some(reg.bind(name, 1, qh, ()));
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(reg.bind(name, version.min(4), qh, ()));
                    state.flush_pending_outputs(qh);
                }
                "wl_output" => {
                    let output: wl_output::WlOutput = reg.bind(name, version.min(4), qh, ());
                    state.spawn_bg_for_output(output, qh);
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for App {
    fn event(
        state: &mut Self,
        proxy: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                proxy.ack_configure(serial);
                if let Some(idx) = state
                    .backgrounds
                    .iter()
                    .position(|bg| bg.layer_surface == *proxy)
                {
                    let bg = &state.backgrounds[idx];
                    let needs_render = bg.output_width != width
                        || bg.output_height != height
                        || bg.width != width
                        || bg.height != height;
                    state.backgrounds[idx].output_width = width;
                    state.backgrounds[idx].output_height = height;
                    if needs_render {
                        if state.render_background(idx, width, height, qh) {
                            remember_image_path(&state.image_path);
                        } else {
                            // Hanya output ini yang gagal. Pertahankan wallpaper
                            // lama jika ada dan tetap melayani output/klien lain.
                            eprintln!(
                                "lowbg: render output {idx} gagal; wallpaper lama dipertahankan"
                            );
                        }
                    }
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.backgrounds.retain(|bg| bg.layer_surface != *proxy);
                if state.backgrounds.is_empty() {
                    state.running = false;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for App {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<wl_compositor::WlCompositor, ()> for App {
    fn event(
        _: &mut Self,
        _: &wl_compositor::WlCompositor,
        _: wl_compositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<wl_shm::WlShm, ()> for App {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<wl_shm_pool::WlShmPool, ()> for App {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<wl_surface::WlSurface, ()> for App {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &zwlr_layer_shell_v1::ZwlrLayerShellV1,
        _: zwlr_layer_shell_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<wl_output::WlOutput, ()> for App {
    fn event(
        _: &mut Self,
        _: &wl_output::WlOutput,
        _: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

fn main() {
    let requested_image = std::env::args_os().nth(1);
    let sock_path = socket_path();

    // Perintah khusus untuk menghentikan daemon secara bersih
    if let Some(arg) = &requested_image
        && arg == "quit"
    {
        if let Ok(mut stream) = UnixStream::connect(&sock_path) {
            if let Err(error) = stream.write_all(b"quit") {
                eprintln!("Gagal mengirim quit: {error}");
            }
            if let Err(error) = stream.shutdown(std::net::Shutdown::Write) {
                eprintln!("Gagal shutdown quit stream: {error}");
            }
        }
        return;
    }

    // `lowbg` tanpa argumen memulihkan pilihan terakhir jika daemon belum
    // berjalan. Jika daemon aktif, tidak perlu membaca konfigurasi persistent.
    if requested_image.is_none() && UnixStream::connect(&sock_path).is_ok() {
        return;
    }

    let image_source = match requested_image {
        Some(image_source) => image_source,
        None => match saved_image_path() {
            Some(image_path) => image_path.into_os_string(),
            None => {
                eprintln!(
                    "Penggunaan:\n  lowbg                     pulihkan wallpaper terakhir\n  lowbg /path/ke/wallpaper pilih + simpan wallpaper\n  lowbg quit                hentikan daemon"
                );
                return;
            }
        },
    };

    // Resolve path absolut agar path relatif (mis. ./wall.jpg) tetap valid di daemon
    let Ok(image_path) = fs::canonicalize(&image_source) else {
        eprintln!(
            "File tidak ditemukan: {}",
            Path::new(&image_source).display()
        );
        return;
    };

    // Jika daemon sudah berjalan, kirim path baru lewat Unix socket lalu keluar
    match UnixStream::connect(&sock_path) {
        Ok(mut stream) => {
            match image_path.to_str() {
                Some(path_str) => {
                    if let Err(error) = stream.write_all(path_str.as_bytes()) {
                        eprintln!("Gagal mengirim path wallpaper: {error}");
                    }
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                }
                None => eprintln!("Path wallpaper bukan UTF-8 valid"),
            }
            return;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error)
            if error.kind() == std::io::ErrorKind::ConnectionRefused
                && socket_owned_by_current_user(&sock_path) =>
        {
            // Hapus hanya socket inactive milik user ini; jangan menghapus
            // regular file, symlink, socket milik user lain, atau socket aktif.
            if let Err(error) = fs::remove_file(&sock_path) {
                eprintln!("Gagal membersihkan stale socket: {error}");
                return;
            }
        }
        Err(error) => {
            eprintln!("Gagal menghubungi daemon: {error}");
            return;
        }
    }

    let listener = match UnixListener::bind(&sock_path) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!(
                "Gagal membuat socket IPC '{}': {error}",
                sock_path.display()
            );
            return;
        }
    };
    if let Err(error) = listener.set_nonblocking(true) {
        eprintln!("Gagal mengaktifkan nonblocking listener: {error}");
        let _ = fs::remove_file(&sock_path); // Baru dibuat oleh instance ini.
        return;
    }

    let _sock_guard = SocketGuard(sock_path.clone());
    if let Err(error) = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)) {
        eprintln!("Gagal membatasi permission socket: {error}");
        return;
    }

    let Ok(conn) = Connection::connect_to_env() else {
        eprintln!("Gagal menghubungi Wayland compositor");
        return;
    };
    let display = conn.display();
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();

    let mut app = App::new(image_path);
    let _registry = display.get_registry(&qh, ());
    if queue.roundtrip(&mut app).is_err() {
        return;
    }

    let mut ipc_clients: Vec<IpcClient> = Vec::new();

    while app.running {
        if queue.dispatch_pending(&mut app).is_err() {
            break;
        }
        if queue.flush().is_err() {
            break;
        }

        if let Some(guard) = queue.prepare_read() {
            let mut pfds = [libc::pollfd {
                fd: -1,
                events: 0,
                revents: 0,
            }; 2 + MAX_IPC_CLIENTS];

            pfds[0] = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            pfds[1] = libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };

            let active_len = ipc_clients.len().min(MAX_IPC_CLIENTS);
            for (i, client) in ipc_clients.iter().take(active_len).enumerate() {
                pfds[2 + i] = libc::pollfd {
                    fd: client.stream.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
            }

            let now = Instant::now();
            let timeout_ms = if active_len == 0 {
                -1
            } else {
                let min_rem = ipc_clients
                    .iter()
                    .take(active_len)
                    .map(|client| client.deadline.saturating_duration_since(now))
                    .min()
                    .unwrap_or(Duration::ZERO);
                i32::try_from(min_rem.as_millis()).unwrap_or(i32::MAX)
            };

            let nfds = libc::nfds_t::try_from(2 + active_len).unwrap_or(2);
            let ret = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, timeout_ms) };
            if ret > 0 && (pfds[0].revents & libc::POLLIN) != 0 {
                let _ = guard.read();
            } else {
                drop(guard);
            }

            if ret >= 0 {
                let now = Instant::now();
                let mut i = active_len;
                while i > 0 {
                    i -= 1;
                    let revents = pfds[2 + i].revents;
                    let ready_or_hup =
                        (revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0;
                    if ready_or_hup {
                        match ipc_clients[i].poll_read(now) {
                            ClientReadStatus::Pending => {}
                            ClientReadStatus::Complete(cmd) => {
                                ipc_clients.swap_remove(i);
                                if cmd == "quit" {
                                    app.running = false;
                                } else {
                                    app.reload_all(PathBuf::from(cmd), &qh);
                                }
                            }
                            ClientReadStatus::ClosedInvalid => {
                                ipc_clients.swap_remove(i);
                            }
                        }
                    } else if now >= ipc_clients[i].deadline {
                        ipc_clients.swap_remove(i);
                    }
                }

                if (pfds[1].revents & libc::POLLIN) != 0 {
                    accept_ipc_clients(&listener, &mut ipc_clients);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_ipc_message(stream: UnixStream, timeout: Duration) -> Option<String> {
        let mut client = IpcClient::new(stream, timeout)?;
        loop {
            let now = Instant::now();
            if now >= client.deadline {
                return None;
            }
            let remaining = client.deadline.saturating_duration_since(now);
            let timeout_ms = i32::try_from(remaining.as_millis()).unwrap_or(i32::MAX);
            let mut pfd = libc::pollfd {
                fd: client.stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ret = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if ret <= 0 {
                return None;
            }
            match client.poll_read(Instant::now()) {
                ClientReadStatus::Pending => {}
                ClientReadStatus::Complete(msg) => return Some(msg),
                ClientReadStatus::ClosedInvalid => return None,
            }
        }
    }

    fn sent_message(payload: &[u8], shutdown_write: bool) -> Option<String> {
        let (server, mut client) = UnixStream::pair().ok()?;
        client.write_all(payload).ok()?;
        if shutdown_write {
            client.shutdown(std::net::Shutdown::Write).ok()?;
        }
        read_ipc_message(server, Duration::from_millis(100))
    }

    #[test]
    fn ipc_requires_clean_complete_utf8_message_before_eof_or_limit() {
        assert_eq!(sent_message(b"quit", true).as_deref(), Some("quit"));
        assert_eq!(
            sent_message(b" /tmp/a b \n", true).as_deref(),
            Some(" /tmp/a b \n")
        );
        assert_eq!(sent_message(b"", true), None);
        assert_eq!(sent_message(b"/tmp/private", false), None);
        assert_eq!(sent_message(b"\xff\xfe", true), None);
        assert_eq!(sent_message(&[b'x'; MAX_IPC_BYTES + 1], true), None);
    }

    #[test]
    fn ipc_slow_drip_cannot_extend_total_deadline() {
        let (server, mut client) = UnixStream::pair().unwrap();
        let writer = std::thread::spawn(move || {
            for _ in 0..10 {
                if client.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let started = Instant::now();
        assert_eq!(read_ipc_message(server, Duration::from_millis(35)), None);
        assert!(started.elapsed() < Duration::from_millis(200));
        writer.join().unwrap();
    }

    #[test]
    fn checked_buffer_layout_rejects_overflow_and_truncation() {
        let one = checked_buffer_layout(1, 1).unwrap();
        assert_eq!(one.byte_size, 4);
        assert_eq!(one.stride_i32, 4);
        assert_eq!(one.width_i32, 1);
        assert_eq!(one.height_i32, 1);
        assert_eq!(one.pool_size, 4);
        assert_eq!(one.damage_width, 1);
        assert_eq!(one.damage_height, 1);

        assert_eq!(checked_buffer_layout(u32::MAX, u32::MAX), None);
        assert_eq!(checked_buffer_layout(u32::MAX, 1), None);
        assert_eq!(checked_buffer_layout(u32::MAX, u32::MAX - 1), None);
        assert_eq!(checked_buffer_layout(i32::MAX as u32 + 1, 1), None);
        assert_eq!(checked_buffer_layout(1, i32::MAX as u32 + 1), None);
    }

    #[test]
    fn persistence_roundtrip_and_validation() {
        let base = std::env::temp_dir().join(format!("lowbg-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let state_file = base.join("lowbg").join("wallpaper");
        let target_img = base.join("wall.png");
        fs::write(&target_img, b"dummy").unwrap();

        assert!(persist_image_path_to(Path::new(""), &state_file).is_err());
        assert!(persist_image_path_to(Path::new("relative/path.png"), &state_file).is_err());
        assert!(persist_image_path_to(Path::new("/tmp/bad\0name.png"), &state_file).is_err());

        persist_image_path_to(&target_img, &state_file).unwrap();
        let meta = fs::metadata(&state_file).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        let restored = saved_image_path_from(&state_file).unwrap();
        assert_eq!(restored, fs::canonicalize(&target_img).unwrap());

        let _ = fs::remove_dir_all(&base);
    }
}
