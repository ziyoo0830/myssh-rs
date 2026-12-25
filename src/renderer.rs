//! GPU 渲染。
//!
//! 思路：每帧把所有格子的背景色和字形画进一张 CPU 位图（framebuffer），
//! 再整张上传给 GPU 显示。
//!
//! 为什么不是"每个字形一个 quad 走 GPU 顶点管线"：
//!   那样要写完整的纹理图集 shader，代码量翻倍；
//!   而终端一屏最多几千个格子，CPU 画完再上传完全够快（1080p 约 2 MB/帧，
//!   60fps 就是 120 MB/s，PCIe 毫无压力）。先跑起来，需要时再上 GPU 管线。
//!
//! shortcut: CPU 合成整帧，1080p@60 约 120MB/s 带宽；超过 4K 或掉帧时改 GPU quad 管线。

use crate::font::{GlyphCache, GlyphSlot};
use crate::term::{DrawCell, DEFAULT_BG};
use alacritty_terminal::vte::ansi::Rgb;
use anyhow::Result;
use pixels::{Pixels, PixelsBuilder, SurfaceTexture};
use std::sync::Arc;
use winit::dpi::PhysicalSize;
use winit::window::Window;

pub struct Renderer {
    pixels: Pixels<'static>,
    glyphs: GlyphCache,
    /// CPU 侧 framebuffer（RGBA）
    frame: Vec<u8>,
    width: u32,
    height: u32,
}

impl Renderer {
    pub fn new(window: Arc<Window>, font_family: &str, font_size: f32) -> Result<Self> {
        let PhysicalSize { width, height } = window.inner_size();
        let width = width.max(1);
        let height = height.max(1);

        // 优先硬件适配器；无 GPU（RDP/VM/老显卡）时 build 失败，
        // 回落到软件适配器（Windows WARP / Linux lavapipe），否则直接闪退无界面。
        let surface = SurfaceTexture::new(width, height, window.clone());
        let pixels = match PixelsBuilder::new(width, height, surface).build() {
            Ok(p) => p,
            Err(_) => PixelsBuilder::new(
                width,
                height,
                SurfaceTexture::new(width, height, window.clone()),
            )
            .request_adapter_options(pixels::wgpu::RequestAdapterOptions {
                power_preference: pixels::wgpu::PowerPreference::default(),
                force_fallback_adapter: true,
                compatible_surface: None,
            })
            .build()?,
        };
        let glyphs = GlyphCache::new(font_family, font_size)?;

        Ok(Self {
            pixels,
            glyphs,
            frame: vec![0; (width * height * 4) as usize],
            width,
            height,
        })
    }

    pub fn cell_size(&self) -> (u32, u32) {
        (self.glyphs.cell_width, self.glyphs.cell_height)
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        let width = width.max(1);
        let height = height.max(1);
        if width == self.width && height == self.height {
            return Ok(());
        }
        self.width = width;
        self.height = height;
        self.frame = vec![0; (width * height * 4) as usize];
        self.pixels.resize_surface(width, height)?;
        self.pixels.resize_buffer(width, height)?;
        Ok(())
    }

    /// 把一屏格子画进 framebuffer 并提交。
    pub fn draw(
        &mut self,
        cells: &[DrawCell],
        cursor: Option<(usize, usize, bool)>,
        selection: Option<(usize, usize, usize, usize)>,
    ) -> Result<()> {
        let (cw, ch) = self.cell_size();
        let (cw, ch) = (cw.max(1), ch.max(1));

        // 清屏
        self.frame.fill(0);
        for px in self.frame.chunks_exact_mut(4) {
            px[0] = DEFAULT_BG.r;
            px[1] = DEFAULT_BG.g;
            px[2] = DEFAULT_BG.b;
            px[3] = 255;
        }

        // 跨行选区：首行从起点到行尾、末行从行首到终点、中间行整行
        let selected = |col: usize, row: usize| -> bool {
            let Some((sc, sr, ec, er)) = selection else {
                return false;
            };
            if row < sr || row > er {
                return false;
            }
            let (c0, c1) = if sr == er {
                (sc, ec)
            } else if row == sr {
                (sc, usize::MAX)
            } else if row == er {
                (0, ec)
            } else {
                (0, usize::MAX)
            };
            (c0..=c1).contains(&col)
        };

        for cell in cells {
            let x0 = (cell.col as u32) * cw;
            let y0 = (cell.row as u32) * ch;
            if x0 >= self.width || y0 >= self.height {
                continue;
            }

            // 选区反色：背景=fg，字符=bg（xterm 风格反选）
            let (fg, bg) = if selected(cell.col, cell.row) {
                (cell.bg, cell.fg)
            } else {
                (cell.fg, cell.bg)
            };

            // 背景
            if bg != DEFAULT_BG {
                self.fill_rect(x0, y0, cw, ch, bg);
            }

            // 字符（空格跳过）
            if cell.ch != ' ' && cell.ch != '\0' && !cell.wide {
                if let Some(slot) = self.glyphs.get(cell.ch, cell.bold) {
                    self.blit_glyph(&slot, x0, y0, fg, ch);
                }
            }
        }

        // 光标：在字符下面叠一个半透明方块
        if let Some((col, row, true)) = cursor {
            let x0 = (col as u32) * cw;
            let y0 = (row as u32) * ch;
            self.fill_rect_blend(x0, y0, cw, ch, [0xd8, 0xd8, 0xd8, 90]);
        }

        self.pixels.frame_mut().copy_from_slice(&self.frame);
        self.pixels.render()?;
        Ok(())
    }

    fn fill_rect(&mut self, x: u32, y: u32, w: u32, h: u32, color: Rgb) {
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        for py in y..y1 {
            for px in x..x1 {
                let i = ((py * self.width + px) * 4) as usize;
                self.frame[i] = color.r;
                self.frame[i + 1] = color.g;
                self.frame[i + 2] = color.b;
                self.frame[i + 3] = 255;
            }
        }
    }

    fn fill_rect_blend(&mut self, x: u32, y: u32, w: u32, h: u32, rgba: [u8; 4]) {
        let alpha = rgba[3] as u32;
        let inv = 255 - alpha;
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        for py in y..y1 {
            for px in x..x1 {
                let i = ((py * self.width + px) * 4) as usize;
                for c in 0..3 {
                    let dst = self.frame[i + c] as u32;
                    self.frame[i + c] = ((rgba[c] as u32 * alpha + dst * inv) / 255) as u8;
                }
            }
        }
    }

    /// 把一个字形贴到 (x0, y0) 单元格，用 fg 染色。
    fn blit_glyph(&mut self, slot: &GlyphSlot, x0: u32, y0: u32, fg: Rgb, cell_h: u32) {
        // 字形相对基线的偏移要换算成相对单元格左上角
        let base_y = y0 + self.glyphs.ascent;
        let gx = x0 as i32 + slot.left;
        let gy = base_y as i32 - slot.top;
        if gy + slot.height as i32 > cell_h as i32 + y0 as i32 + 4 {
            // 字形超出单元格太多（降部），仍然画，只是不裁剪
        }

        let atlas = self.glyphs.atlas();
        let aw = self.glyphs.atlas_size();
        for row in 0..slot.height {
            for col in 0..slot.width {
                let ax = slot.x + col;
                let ay = slot.y + row;
                let a = atlas[((ay * aw + ax) * 4 + 3) as usize] as u32;
                if a == 0 {
                    continue;
                }
                let px = gx + col as i32;
                let py = gy + row as i32;
                if px < 0 || py < 0 || px >= self.width as i32 || py >= self.height as i32 {
                    continue;
                }
                let i = ((py as u32 * self.width + px as u32) * 4) as usize;
                let inv = 255 - a;
                self.frame[i] = ((fg.r as u32 * a + self.frame[i] as u32 * inv) / 255) as u8;
                self.frame[i + 1] =
                    ((fg.g as u32 * a + self.frame[i + 1] as u32 * inv) / 255) as u8;
                self.frame[i + 2] =
                    ((fg.b as u32 * a + self.frame[i + 2] as u32 * inv) / 255) as u8;
                self.frame[i + 3] = 255;
            }
        }
    }
}
