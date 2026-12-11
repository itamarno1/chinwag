//! VP8 for watching streams: RTP payload unpacking (RFC 7741) and decoding
//! through libvpx, which is loaded at runtime. Without libvpx chinwag simply
//! doesn't offer VP8 to Discord, and H.264 keeps working.

use std::ffi::{CStr, c_char, c_int, c_long, c_uint, c_void};
use std::sync::OnceLock;

/// Payload types we announce for VP8 (and its retransmissions).
pub const VP8_PT: u8 = 103;
pub const VP8_RTX_PT: u8 = 104;

/// Rebuilds a VP8 frame from RTP payloads: each starts with a payload
/// descriptor (RFC 7741 section 4.2) that is stripped.
pub fn vp8_frame(payloads: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in payloads {
        if let Some(skip) = descriptor_len(p) {
            out.extend_from_slice(&p[skip..]);
        }
    }
    out
}

/// Length of the VP8 payload descriptor at the start of `p`.
fn descriptor_len(p: &[u8]) -> Option<usize> {
    let mut i = 1;
    if *p.first()? & 0x80 != 0 {
        let ext = *p.get(1)?;
        i = 2;
        if ext & 0x80 != 0 {
            // PictureID: 7 or 15 bits.
            i += if *p.get(i)? & 0x80 != 0 { 2 } else { 1 };
        }
        if ext & 0x40 != 0 {
            i += 1; // TL0PICIDX
        }
        if ext & 0x30 != 0 {
            i += 1; // TID / KEYIDX
        }
    }
    (i <= p.len()).then_some(i)
}

/// Splits a VP8 frame into RTP payloads with a minimal descriptor (tests,
/// and the reverse of `vp8_frame`).
pub fn packetize_vp8(frame: &[u8], max: usize, picture_id: u16) -> Vec<Vec<u8>> {
    frame
        .chunks(max - 4)
        .enumerate()
        .map(|(i, c)| {
            let start = if i == 0 { 0x10 } else { 0 };
            let mut p = vec![0x80 | start, 0x80, 0x80 | ((picture_id >> 8) as u8 & 0x7F), picture_id as u8];
            p.extend_from_slice(c);
            p
        })
        .collect()
}

// ---- libvpx, loaded at runtime ----------------------------------------

const VPX_DECODER_ABI_VERSION: c_int = 3 + 4 + 5;
const VPX_IMG_FMT_I420: c_int = 0x100 | 2;

#[repr(C)]
struct VpxCodecCtx {
    name: *const c_char,
    iface: *const c_void,
    err: c_int,
    err_detail: *const c_char,
    init_flags: c_long,
    config: *const c_void,
    priv_: *mut c_void,
}

#[repr(C)]
struct VpxImage {
    fmt: c_int,
    cs: c_int,
    range: c_int,
    w: c_uint,
    h: c_uint,
    bit_depth: c_uint,
    d_w: c_uint,
    d_h: c_uint,
    r_w: c_uint,
    r_h: c_uint,
    x_chroma_shift: c_uint,
    y_chroma_shift: c_uint,
    planes: [*mut u8; 4],
    stride: [c_int; 4],
    bps: c_int,
    user_priv: *mut c_void,
    img_data: *mut u8,
    img_data_owner: c_int,
    self_allocd: c_int,
    fb_priv: *mut c_void,
}

struct Vpx {
    _lib: libloading::Library,
    vp8_dx: unsafe extern "C" fn() -> *const c_void,
    init: unsafe extern "C" fn(*mut VpxCodecCtx, *const c_void, *const c_void, c_long, c_int) -> c_int,
    decode: unsafe extern "C" fn(*mut VpxCodecCtx, *const u8, c_uint, *mut c_void, c_long) -> c_int,
    get_frame: unsafe extern "C" fn(*mut VpxCodecCtx, *mut *const c_void) -> *const VpxImage,
    destroy: unsafe extern "C" fn(*mut VpxCodecCtx) -> c_int,
    err_to_string: unsafe extern "C" fn(c_int) -> *const c_char,
}

// SAFETY: the function pointers and the library handle are plain shared data.
unsafe impl Send for Vpx {}
unsafe impl Sync for Vpx {}

static VPX: OnceLock<Result<Vpx, String>> = OnceLock::new();

fn vpx() -> Result<&'static Vpx, String> {
    VPX.get_or_init(|| {
        let names = ["libvpx.so.12", "libvpx.so.11", "libvpx.so.9", "libvpx.so.8", "libvpx.so.7", "libvpx.so"];
        let mut last = String::from("libvpx not found");
        for name in names {
            // SAFETY: loading libvpx runs no code beyond its initialisers.
            match unsafe { libloading::Library::new(name) } {
                Ok(lib) => {
                    // SAFETY: the symbol types match libvpx's public headers.
                    let loaded = unsafe {
                        (|| -> Result<Vpx, libloading::Error> {
                            Ok(Vpx {
                                vp8_dx: *lib.get(b"vpx_codec_vp8_dx\0")?,
                                init: *lib.get(b"vpx_codec_dec_init_ver\0")?,
                                decode: *lib.get(b"vpx_codec_decode\0")?,
                                get_frame: *lib.get(b"vpx_codec_get_frame\0")?,
                                destroy: *lib.get(b"vpx_codec_destroy\0")?,
                                err_to_string: *lib.get(b"vpx_codec_err_to_string\0")?,
                                _lib: lib,
                            })
                        })()
                    };
                    return loaded.map_err(|e| e.to_string());
                }
                Err(e) => last = e.to_string(),
            }
        }
        Err(last)
    })
    .as_ref()
    .map_err(Clone::clone)
}

/// Whether VP8 streams can be shown (libvpx is installed).
pub fn available() -> bool {
    match vpx() {
        Ok(_) => true,
        Err(e) => {
            static LOGGED: OnceLock<()> = OnceLock::new();
            LOGGED.get_or_init(|| tracing::info!("VP8 unavailable: {e}"));
            false
        }
    }
}

pub struct Vp8Decoder {
    vpx: &'static Vpx,
    ctx: Box<VpxCodecCtx>,
}

// SAFETY: the decoder context is only used from the thread that owns it.
unsafe impl Send for Vp8Decoder {}

impl Drop for Vp8Decoder {
    fn drop(&mut self) {
        // SAFETY: ctx was initialised by vpx_codec_dec_init_ver.
        unsafe { (self.vpx.destroy)(&mut *self.ctx) };
    }
}

impl Vp8Decoder {
    pub fn new() -> Result<Self, String> {
        let vpx = vpx()?;
        let mut ctx = Box::new(VpxCodecCtx {
            name: std::ptr::null(),
            iface: std::ptr::null(),
            err: 0,
            err_detail: std::ptr::null(),
            init_flags: 0,
            config: std::ptr::null(),
            priv_: std::ptr::null_mut(),
        });
        // SAFETY: a zeroed context, libvpx's own interface, no config.
        let err = unsafe { (vpx.init)(&mut *ctx, (vpx.vp8_dx)(), std::ptr::null(), 0, VPX_DECODER_ABI_VERSION) };
        if err != 0 {
            return Err(format!("VP8 decoder: {}", vpx_error(vpx, err)));
        }
        Ok(Self { vpx, ctx })
    }

    /// Decodes one frame into (width, height, RGBA).
    pub fn decode(&mut self, frame: &[u8]) -> Result<Option<(usize, usize, Vec<u8>)>, String> {
        // SAFETY: the data pointer and length describe `frame`.
        let err = unsafe {
            (self.vpx.decode)(&mut *self.ctx, frame.as_ptr(), frame.len() as c_uint, std::ptr::null_mut(), 0)
        };
        if err != 0 {
            return Err(vpx_error(self.vpx, err));
        }
        let mut iter: *const c_void = std::ptr::null();
        let mut out = None;
        loop {
            // SAFETY: images stay valid until the next decode call.
            let img = unsafe { (self.vpx.get_frame)(&mut *self.ctx, &mut iter) };
            if img.is_null() {
                break;
            }
            // SAFETY: non-null image from libvpx.
            let img = unsafe { &*img };
            if img.fmt != VPX_IMG_FMT_I420 {
                return Err(format!("unsupported VP8 picture format {:#x}", img.fmt));
            }
            let (w, h) = (img.d_w as usize, img.d_h as usize);
            let plane = |i: usize, rows: usize| {
                // SAFETY: each plane holds stride × rows bytes.
                unsafe { std::slice::from_raw_parts(img.planes[i], img.stride[i] as usize * rows) }
            };
            let (y, u, v) = (plane(0, h), plane(1, h.div_ceil(2)), plane(2, h.div_ceil(2)));
            let strides = (img.stride[0] as usize, img.stride[1] as usize, img.stride[2] as usize);
            out = Some((w, h, i420_to_rgba(y, u, v, strides, w, h)));
        }
        Ok(out)
    }
}

fn vpx_error(vpx: &Vpx, err: c_int) -> String {
    // SAFETY: libvpx returns a static string for any error code.
    unsafe { CStr::from_ptr((vpx.err_to_string)(err)) }.to_string_lossy().into_owned()
}

/// BT.601 limited-range YUV 4:2:0 to RGBA.
pub fn i420_to_rgba(y: &[u8], u: &[u8], v: &[u8], strides: (usize, usize, usize), w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![255u8; w * h * 4];
    for row in 0..h {
        for col in 0..w {
            let yy = (y[row * strides.0 + col] as i32 - 16) * 298;
            let uu = u[(row / 2) * strides.1 + col / 2] as i32 - 128;
            let vv = v[(row / 2) * strides.2 + col / 2] as i32 - 128;
            let o = (row * w + col) * 4;
            out[o] = ((yy + 409 * vv + 128) >> 8).clamp(0, 255) as u8;
            out[o + 1] = ((yy - 100 * uu - 208 * vv + 128) >> 8).clamp(0, 255) as u8;
            out[o + 2] = ((yy + 516 * uu + 128) >> 8).clamp(0, 255) as u8;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptors_are_stripped() {
        // Minimal (no extension), and with picture ID (15 bit) + TL0PICIDX + TID.
        assert_eq!(vp8_frame(&[vec![0x10, 1, 2]]), vec![1, 2]);
        assert_eq!(vp8_frame(&[vec![0x90, 0xE0, 0x81, 0x02, 7, 0x20, 3, 4]]), vec![3, 4]);
        let frame: Vec<u8> = (0..3000u32).map(|i| i as u8).collect();
        assert_eq!(vp8_frame(&packetize_vp8(&frame, 1100, 300)), frame);
    }

    #[test]
    fn grey_yuv_is_grey() {
        let (y, u, v) = (vec![126u8; 4], vec![128u8; 1], vec![128u8; 1]);
        let rgba = i420_to_rgba(&y, &u, &v, (2, 1, 1), 2, 2);
        assert_eq!(&rgba[..4], &[128, 128, 128, 255]);
    }

    /// Decodes a real VP8 video made with ffmpeg (skipped without ffmpeg/libvpx).
    #[test]
    fn decodes_ffmpeg_vp8_through_rtp() {
        if !available() {
            eprintln!("libvpx missing; skipped");
            return;
        }
        let dir = std::env::temp_dir().join(format!("chinwag-vp8-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ivf = dir.join("test.ivf");
        let made = std::process::Command::new("ffmpeg")
            .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x180:rate=30", "-frames:v", "20"])
            .args(["-c:v", "libvpx", "-b:v", "500k"])
            .arg(&ivf)
            .status();
        if !made.is_ok_and(|s| s.success()) {
            eprintln!("ffmpeg with libvpx missing; skipped");
            return;
        }
        let data = std::fs::read(&ivf).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        // IVF: 32-byte file header, then (12-byte frame header + frame)*.
        let mut off = u16::from_le_bytes([data[6], data[7]]) as usize;
        let mut dec = Vp8Decoder::new().unwrap();
        let mut pictures = 0;
        while off + 12 <= data.len() {
            let len = u32::from_le_bytes(data[off..off + 4].try_into().unwrap()) as usize;
            let frame = &data[off + 12..off + 12 + len];
            off += 12 + len;
            let rebuilt = vp8_frame(&packetize_vp8(frame, 1100, pictures as u16));
            if let Some((w, h, rgba)) = dec.decode(&rebuilt).unwrap() {
                assert_eq!((w, h, rgba.len()), (320, 180, 320 * 180 * 4));
                pictures += 1;
            }
        }
        assert_eq!(pictures, 20);
    }
}
