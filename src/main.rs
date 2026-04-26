#![no_main]
#![no_std]

extern crate alloc;
use alloc::vec::Vec;
use core::sync::atomic::{Ordering, compiler_fence};
use core::time::Duration;

use uefi::prelude::*;
use uefi::boot;
use uefi::proto::console::text::Input;
use uefi::proto::media::fs::SimpleFileSystem;
use uefi::fs::FileSystem;
use uefi::cstr16;
use uefi::proto::console::gop::PixelFormat;

use rustzx_core::{Emulator, RustzxSettings, EmulationMode};
use rustzx_core::zx::machine::ZXMachine;
use rustzx_core::host::{
    Host, HostContext, FrameBuffer, FrameBufferSource,
    Stopwatch, BufferCursor, RomSet, RomFormat,
    StubIoExtender, StubDebugInterface,
};
use rustzx_core::zx::video::colors::{ZXColor, ZXBrightness};

// ==========================================
// Реальный таймер (RDTSC)
// ==========================================
struct RdtscStopwatch {
    start: u64,
}

impl Stopwatch for RdtscStopwatch {
    fn new() -> Self {
        Self {
            start: unsafe { core::arch::x86_64::_rdtsc() },
        }
    }
    fn measure(&self) -> Duration {
        let now = unsafe { core::arch::x86_64::_rdtsc() };
        // ~2.0 ГГц: 2_000_000 тиков ≈ 1 мс
        let ms = now.saturating_sub(self.start) / 2_000_000;
        Duration::from_millis(ms)
    }
}

// ==========================================
// Контекст GOP
// ==========================================
#[derive(Clone, Copy)]
struct GopContext {
    fb_ptr: *mut u8,
    pitch_bytes: usize,
    format: PixelFormat,
    scale: usize,
    offset_x: usize,
    offset_y: usize,
    #[allow(dead_code)] width: usize,
    #[allow(dead_code)] height: usize,
}
unsafe impl Send for GopContext {}
unsafe impl Sync for GopContext {}

// ==========================================
// UEFI FrameBuffer
// ==========================================
struct UefiFrameBuffer {
    ctx: GopContext,
}

impl FrameBuffer for UefiFrameBuffer {
    type Context = GopContext;
    fn new(_w: usize, _h: usize, _src: FrameBufferSource, ctx: Self::Context) -> Self {
        Self { ctx }
    }

    #[inline(always)]
    fn set_color(&mut self, x: usize, y: usize, color: ZXColor, brightness: ZXBrightness) {
        if x >= 320 || y >= 256 {
            return;
        }

        let c_idx = color as u8;
        let bright = matches!(brightness, ZXBrightness::Bright);
        let intensity = if bright { 0xFF } else { 0x88 };
        let [r, g, b] = match c_idx {
            0 => [0x00, 0x00, 0x00],
            1 => [0x00, 0x00, intensity],
            2 => [intensity, 0x00, 0x00],
            3 => [intensity, 0x00, intensity],
            4 => [0x00, intensity, 0x00],
            5 => [0x00, intensity, intensity],
            6 => [intensity, intensity, 0x00],
            7 => [intensity, intensity, intensity],
            _ => [0x00, 0x00, 0x00],
        };

        let pixel = match self.ctx.format {
            PixelFormat::Bgr | PixelFormat::Bitmask => [b, g, r, 0xFF],
            PixelFormat::Rgb => [r, g, b, 0xFF],
            PixelFormat::BltOnly => return,
        };

        let scale = self.ctx.scale;
        let sx = self.ctx.offset_x + x.saturating_mul(scale);
        let sy = self.ctx.offset_y + y.saturating_mul(scale);
        let ptr = self.ctx.fb_ptr;
        let pitch = self.ctx.pitch_bytes;
        let max_w = self.ctx.width;
        let max_h = self.ctx.height;

        for dy in 0..scale {
            let py = sy + dy;
            if py >= max_h {
                break;
            }
            let row_ptr = unsafe { ptr.add(py * pitch) };
            for dx in 0..scale {
                let px = sx + dx;
                if px >= max_w {
                    break;
                }
                unsafe {
                    core::ptr::copy_nonoverlapping(pixel.as_ptr(), row_ptr.add(px * 4), 4);
                }
            }
        }
        compiler_fence(Ordering::SeqCst);
    }
}

// ==========================================
// Host Context
// ==========================================
struct UefiContext {
    gop: GopContext,
}

impl HostContext<UefiHost> for UefiContext {
    fn frame_buffer_context(&self) -> <UefiFrameBuffer as FrameBuffer>::Context {
        self.gop
    }
}

// ==========================================
// RomSet
// ==========================================
struct SimpleRom {
    payload: Vec<u8>,
    page_index: usize,
}

impl SimpleRom {
    fn new(payload: Vec<u8>) -> Self {
        Self {
            payload,
            page_index: 0,
        }
    }
}

impl RomSet for SimpleRom {
    type Asset = BufferCursor<Vec<u8>>;
    fn format(&self) -> RomFormat {
        RomFormat::Binary16KPages
    }
    fn next_asset(&mut self) -> Option<Self::Asset> {
        if self.page_index == 0 && self.payload.len() >= 16384 {
            self.page_index += 1;
            Some(BufferCursor::new(self.payload[..16384].to_vec()))
        } else {
            None
        }
    }
}

// ==========================================
// Типы & Host (без клавиатуры пока)
// ==========================================
type UefiTapeAsset = BufferCursor<Vec<u8>>;

struct UefiHost;

impl Host for UefiHost {
    type Context = UefiContext;
    type TapeAsset = UefiTapeAsset;
    type FrameBuffer = UefiFrameBuffer;
    type EmulationStopwatch = RdtscStopwatch;
    type IoExtender = StubIoExtender; // <-- Заглушка вместо клавиатуры
    type DebugInterface = StubDebugInterface;
}

// ==========================================
// Entry point
// ==========================================
#[entry]
fn main() -> Status {
    uefi::helpers::init().expect("UEFI init failed");

    uefi::println!("[safeBgrt] Starting...");

    // --- 1. Инициализация GOP ---
    let gop_handle = match boot::get_handle_for_protocol::<uefi::proto::console::gop::GraphicsOutput>()
    {
        Ok(h) => h,
        Err(_) => {
            uefi::println!("[ERROR] GOP not found");
            return Status::NOT_FOUND;
        }
    };
    let mut gop =
        match boot::open_protocol_exclusive::<uefi::proto::console::gop::GraphicsOutput>(gop_handle)
        {
            Ok(p) => p,
            Err(_) => {
                uefi::println!("[ERROR] Failed to open GOP");
                return Status::ABORTED;
            }
        };
    let mode = gop.current_mode_info();
    let (gop_w, gop_h) = mode.resolution();
    let fb_ptr = gop.frame_buffer().as_mut_ptr();
    let fmt = mode.pixel_format();

    uefi::println!("[GOP] Initialized {}x{}", gop_w, gop_h);

    let stride_px = mode.stride();
    let raw_pitch = (stride_px * 4).max(gop_w * 4);
    let pitch_bytes = (raw_pitch + 63) & !63;

    let scale = (gop_w / 320).min(gop_h / 256).max(1);
    let offset_x = (gop_w - 320 * scale) / 2;
    let offset_y = (gop_h - 256 * scale) / 2;

    let gop_ctx = GopContext {
        fb_ptr,
        pitch_bytes,
        format: fmt,
        width: gop_w,
        height: gop_h,
        scale,
        offset_x,
        offset_y,
    };

    // --- 2. Настройки и Контекст ---
    let settings = RustzxSettings {
        machine: ZXMachine::Sinclair48K,
        emulation_mode: EmulationMode::Max,
        tape_fastload_enabled: false,
        kempston_enabled: false,
        mouse_enabled: false,
    };
    let ctx = UefiContext { gop: gop_ctx };

    uefi::println!("[EMU] Creating emulator...");
    let mut emu: Emulator<UefiHost> = match Emulator::new(settings, ctx) {
        Ok(e) => e,
        Err(_) => {
            uefi::println!("[ERROR] Emulator creation failed");
            return Status::ABORTED;
        }
    };

    // --- 3. Загрузка ROM ---
    uefi::println!("[FS] Loading ROM...");
    let fs_handle = match boot::get_handle_for_protocol::<SimpleFileSystem>() {
        Ok(h) => h,
        Err(_) => {
            uefi::println!("[ERROR] FileSystem not found");
            return Status::UNSUPPORTED;
        }
    };
    let fs_proto = match boot::open_protocol_exclusive::<SimpleFileSystem>(fs_handle) {
        Ok(p) => p,
        Err(_) => {
            uefi::println!("[ERROR] FileSystem open failed");
            return Status::ABORTED;
        }
    };
    let mut fs = FileSystem::new(fs_proto);

    let rom_payload: Vec<u8> = match fs.read(cstr16!("48.rom")) {
        Ok(b) => b,
        Err(_) => {
            uefi::println!("[ERROR] ROM read failed");
            return Status::NOT_FOUND;
        }
    };

    if rom_payload.len() != 16384 {
        uefi::println!("[ERROR] Invalid ROM size: {}", rom_payload.len());
        return Status::INVALID_PARAMETER;
    }

    uefi::println!("[ROM] Loaded {} bytes", rom_payload.len());

    if emu.load_rom(SimpleRom::new(rom_payload)).is_err() {
        uefi::println!("[ERROR] ROM load into emulator failed");
        return Status::ABORTED;
    }

    // Очистка экрана
    unsafe {
        core::ptr::write_bytes(fb_ptr, 0, gop_h * pitch_bytes);
    }

    uefi::println!("[EMU] Entering live loop (50 FPS)...");
    uefi::println!("[INFO] Press Ctrl+A in QEMU window to exit");

    // === ЖИВОЙ ЦИКЛ ===
    // Эмуляция идёт непрерывно, выход по закрытию окна или Ctrl+A в QEMU
    loop {
        if emu.emulate_frames(Duration::from_millis(20)).is_err() {
            uefi::println!("[ERROR] Emulation step failed");
            break;
        }
    }

    Status::SUCCESS
}