use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::ptr;

use image::ImageReader;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1, zwlr_layer_surface_v1,
};

struct SocketGuard(PathBuf);

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct BgSurface {
    output: wl_output::WlOutput,
    surface: wl_surface::WlSurface,
    layer_surface: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    buffer: Option<wl_buffer::WlBuffer>,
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
        let Some(shm) = &self.shm else { return false };
        if width == 0 || height == 0 {
            return false;
        }

        let Some(pixels_argb) = load_and_scale_cover(&self.image_path, width, height) else {
            return false;
        };

        let stride = (width as usize) * 4;
        let byte_size = stride * (height as usize);

        let fd = unsafe { libc::memfd_create(c"lowbg".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return false;
        }
        if unsafe { libc::ftruncate(fd, byte_size as libc::off_t) } < 0 {
            unsafe { libc::close(fd) };
            return false;
        }

        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                byte_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            unsafe { libc::close(fd) };
            return false;
        }

        unsafe {
            ptr::copy_nonoverlapping(pixels_argb.as_ptr(), ptr.cast::<u32>(), pixels_argb.len());
            // Lepas mapping klien segera agar RSS tetap di bawah ~1 MB
            libc::munmap(ptr, byte_size);
        }
        drop(pixels_argb);

        let borrowed_fd = unsafe { BorrowedFd::borrow_raw(fd) };
        let pool = shm.create_pool(borrowed_fd, byte_size as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            wl_shm::Format::Argb8888,
            qh,
            (),
        );
        pool.destroy();
        unsafe { libc::close(fd) };

        let bg = &mut self.backgrounds[idx];
        if let Some(old) = bg.buffer.replace(buffer) {
            old.destroy();
        }
        bg.width = width;
        bg.height = height;

        bg.surface.attach(bg.buffer.as_ref(), 0, 0);
        bg.surface.damage_buffer(0, 0, width as i32, height as i32);
        bg.surface.commit();
        true
    }

    fn reload_all(&mut self, new_path: PathBuf, qh: &QueueHandle<Self>) {
        if fs::metadata(&new_path).is_err() {
            return;
        }
        let prev_path = std::mem::replace(&mut self.image_path, new_path);
        for i in 0..self.backgrounds.len() {
            let w = self.backgrounds[i].width;
            let h = self.backgrounds[i].height;
            if w > 0 && h > 0 && !self.render_background(i, w, h, qh) {
                // Kembalikan path lama jika file baru gagal di-decode
                self.image_path = prev_path;
                return;
            }
        }
    }
}

fn socket_path() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        PathBuf::from(dir).join("lowbg.sock")
    } else {
        PathBuf::from("/tmp/lowbg.sock")
    }
}

fn handle_ipc_clients(listener: &UnixListener, app: &mut App, qh: &QueueHandle<App>) {
    let mut buf = [0u8; 4096];
    while let Ok((mut stream, _)) = listener.accept() {
        let mut total = 0usize;
        while total < buf.len() {
            match stream.read(&mut buf[total..]) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        if total > 0 {
            if let Ok(raw_str) = std::str::from_utf8(&buf[..total]) {
                let cmd = raw_str.trim();
                if cmd == "quit" {
                    app.running = false;
                } else if !cmd.is_empty() {
                    app.reload_all(PathBuf::from(cmd), qh);
                }
            }
        }
    }
}

/// Decode gambar dan lakukan aspect-fill (cover) scaling dengan bilinear interpolation
fn load_and_scale_cover(path: &Path, dst_w: u32, dst_h: u32) -> Option<Vec<u32>> {
    let img = ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?
        .to_rgba8();

    let (src_w, src_h) = img.dimensions();
    if src_w == 0 || src_h == 0 {
        return None;
    }

    let raw = img.as_raw();
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let sw = src_w as usize;
    let sh = src_h as usize;

    let scale_x = (dst_w as f32) / (src_w as f32);
    let scale_y = (dst_h as f32) / (src_h as f32);
    let scale = scale_x.max(scale_y);

    let offset_x = ((src_w as f32) * scale - (dst_w as f32)) * 0.5;
    let offset_y = ((src_h as f32) * scale - (dst_h as f32)) * 0.5;
    let inv_scale = 1.0 / scale;

    let mut out = vec![0u32; dw * dh];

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
        if let wl_registry::Event::Global { name, interface, version } = event {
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
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                proxy.ack_configure(serial);
                if let Some(idx) = state
                    .backgrounds
                    .iter()
                    .position(|bg| bg.layer_surface == *proxy)
                {
                    if state.backgrounds[idx].width != width || state.backgrounds[idx].height != height {
                        let had_buffer = state.backgrounds[idx].buffer.is_some();
                        if !state.render_background(idx, width, height, qh) && !had_buffer {
                            state.running = false;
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
    fn event(_: &mut Self, _: &wl_buffer::WlBuffer, _: wl_buffer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_compositor::WlCompositor, ()> for App {
    fn event(_: &mut Self, _: &wl_compositor::WlCompositor, _: wl_compositor::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_shm::WlShm, ()> for App {
    fn event(_: &mut Self, _: &wl_shm::WlShm, _: wl_shm::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_shm_pool::WlShmPool, ()> for App {
    fn event(_: &mut Self, _: &wl_shm_pool::WlShmPool, _: wl_shm_pool::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_surface::WlSurface, ()> for App {
    fn event(_: &mut Self, _: &wl_surface::WlSurface, _: wl_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for App {
    fn event(_: &mut Self, _: &zwlr_layer_shell_v1::ZwlrLayerShellV1, _: zwlr_layer_shell_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<wl_output::WlOutput, ()> for App {
    fn event(_: &mut Self, _: &wl_output::WlOutput, _: wl_output::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

fn main() {
    let Some(arg) = std::env::args_os().nth(1) else {
        eprintln!("Penggunaan: lowbg /path/ke/wallpaper.(png|jpg|webp) | quit");
        return;
    };

    let sock_path = socket_path();

    // Perintah khusus untuk menghentikan daemon secara bersih
    if arg == "quit" {
        if let Ok(mut stream) = UnixStream::connect(&sock_path) {
            let _ = stream.write_all(b"quit");
        }
        return;
    }

    // Resolve path absolut agar path relatif (mis. ./wall.jpg) tetap valid di daemon
    let Ok(image_path) = fs::canonicalize(&arg) else {
        eprintln!("File tidak ditemukan: {}", Path::new(&arg).display());
        return;
    };

    // Jika daemon sudah berjalan, kirim path baru lewat Unix socket lalu keluar
    if let Ok(mut stream) = UnixStream::connect(&sock_path) {
        if let Some(path_str) = image_path.to_str() {
            let _ = stream.write_all(path_str.as_bytes());
        }
        return;
    }

    // Bersihkan sisa socket lama jika daemon sebelumnya terhenti paksa
    let _ = fs::remove_file(&sock_path);
    let Ok(listener) = UnixListener::bind(&sock_path) else {
        eprintln!("Gagal membuat socket IPC: {}", sock_path.display());
        return;
    };
    let _ = listener.set_nonblocking(true);
    let _sock_guard = SocketGuard(sock_path);

    let Ok(conn) = Connection::connect_to_env() else { return };
    let display = conn.display();
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();

    let mut app = App::new(image_path);
    let _registry = display.get_registry(&qh, ());
    if queue.roundtrip(&mut app).is_err() {
        return;
    }

    while app.running {
        if queue.dispatch_pending(&mut app).is_err() {
            break;
        }
        if queue.flush().is_err() {
            break;
        }

        if let Some(guard) = queue.prepare_read() {
            let mut pfds = [
                libc::pollfd {
                    fd: guard.connection_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];

            let ret = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
            if ret > 0 {
                if (pfds[0].revents & libc::POLLIN) != 0 {
                    let _ = guard.read();
                } else {
                    drop(guard);
                }
                if (pfds[1].revents & libc::POLLIN) != 0 {
                    handle_ipc_clients(&listener, &mut app, &qh);
                }
            } else {
                drop(guard);
            }
        }
    }
}
