//! 字形光栅化缓存。
//!
//! crossfont 光栅化出的位图存进一张图集，每个字形只光栅化一次。
//! 图集让渲染时只有一个纹理、一次 draw call。

use anyhow::{Context, Result};
use crossfont::{
    BitmapBuffer, FontDesc, FontKey, GlyphKey, Rasterize, RasterizedGlyph, Size, Slant, Style,
    Weight,
};
use std::collections::HashMap;

/// 一个字形在图集里的位置。
#[derive(Clone, Copy, Debug, Default)]
pub struct GlyphSlot {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// 相对基线的水平偏移（像素）
    pub left: i32,
    /// 相对基线的垂直偏移（像素，向下为正）
    pub top: i32,
}

/// 图集尺寸。2048×2048 RGBA 约 16 MB，够放几千个字形。
const ATLAS_SIZE: u32 = 2048;

pub struct GlyphCache {
    rasterizer: crossfont::Rasterizer,
    font_key: FontKey,
    /// 粗体字面按需加载后缓存在这
    bold_key: Option<FontKey>,
    /// 字体族名，用于加载粗体
    family: String,
    font_size: Size,
    atlas: Vec<u8>,
    /// shelf 打包的游标
    cursor_x: u32,
    cursor_y: u32,
    shelf_height: u32,
    cache: HashMap<(char, bool), GlyphSlot>,
    /// 单元格尺寸，由 'M' 量出来
    pub cell_width: u32,
    pub cell_height: u32,
    /// 基线相对单元格顶部的偏移
    pub ascent: u32,
    /// 图集有改动，需要重新上传 GPU
    pub dirty: bool,
}

impl GlyphCache {
    pub fn new(font_family: &str, font_size: f32) -> Result<Self> {
        let mut rasterizer =
            crossfont::Rasterizer::new().context("初始化字体光栅化器失败")?;
        let size = Size::new(font_size);
        let desc = FontDesc::new(
            font_family,
            Style::Description {
                slant: Slant::Normal,
                weight: Weight::Normal,
            },
        );
        let font_key = rasterizer
            .load_font(&desc, size)
            .with_context(|| format!("加载字体 {font_family} 失败"))?;
        let metrics = rasterizer.metrics(font_key, size)?;

        let mut me = Self {
            rasterizer,
            font_key,
            bold_key: None,
            family: font_family.to_string(),
            font_size: size,
            atlas: vec![0; (ATLAS_SIZE * ATLAS_SIZE * 4) as usize],
            cursor_x: 0,
            cursor_y: 0,
            shelf_height: 0,
            cache: HashMap::new(),
            cell_width: 0,
            cell_height: 0,
            ascent: 0,
            dirty: true,
        };

        // 用 'M' 量单元格：等宽字体里它代表标准字符宽度。
        let slot = me.rasterize('M', false)?;
        me.cell_width = metrics.average_advance.round() as u32;
        if me.cell_width == 0 {
            me.cell_width = slot.width;
        }
        me.cell_height = metrics.line_height.round().max(1.0) as u32;
        // ascent = 行高 - descent（descent 在 crossfont 里是负值）
        me.ascent = (me.cell_height as f64 + metrics.descent as f64).round() as u32;
        // crossfont 的 FreeType metrics() 对部分字体返回 line_height=0/descent=0，
        // 导致 cell_height=1、ascent=1，字符整体上移被裁。用 'M' 字形实测高度兜底。
        if me.cell_height <= 1 && slot.height > 1 {
            me.cell_height = slot.height as u32 + 2; // +2 给升部/降部留余量
            me.ascent = (slot.top + 1).max(1) as u32; // 基线到单元格顶部
        }

        if me.cell_width == 0 || me.cell_height == 0 {
            anyhow::bail!(
                "字体度量异常：单元格 {}×{}",
                me.cell_width,
                me.cell_height
            );
        }
        Ok(me)
    }

    pub fn atlas(&self) -> &[u8] {
        &self.atlas
    }

    pub fn atlas_size(&self) -> u32 {
        ATLAS_SIZE
    }

    /// 取一个字形，没有就光栅化并塞进图集。
    pub fn get(&mut self, ch: char, bold: bool) -> Option<GlyphSlot> {
        if let Some(slot) = self.cache.get(&(ch, bold)) {
            return Some(*slot);
        }
        let slot = self.rasterize(ch, bold).ok()?;
        self.cache.insert((ch, bold), slot);
        Some(slot)
    }

    fn rasterize(&mut self, ch: char, bold: bool) -> Result<GlyphSlot> {
        // 粗体走单独的 font_key（同一 family 的 Bold 字面）
        let key = if bold {
            self.bold_font_key()?
        } else {
            self.font_key
        };
        let glyph: RasterizedGlyph = self.rasterizer.get_glyph(GlyphKey {
            character: ch,
            font_key: key,
            size: self.font_size,
        })?;

        let w = glyph.width.max(1) as u32;
        let h = glyph.height.max(1) as u32;

        // shelf 打包：一行放满就换下一行
        if self.cursor_x + w > ATLAS_SIZE {
            self.cursor_y += self.shelf_height;
            self.cursor_x = 0;
            self.shelf_height = 0;
        }
        if self.cursor_y + h > ATLAS_SIZE {
            // 图集满了：清空重来。字形数很少时会走到这里。
            self.atlas.fill(0);
            self.cache.clear();
            self.cursor_x = 0;
            self.cursor_y = 0;
            self.shelf_height = 0;
        }

        let (ox, oy) = (self.cursor_x, self.cursor_y);
        match &glyph.buffer {
            BitmapBuffer::Rgb(buf) => {
                // 单通道 alpha mask：每像素 1 字节，转成白色 RGBA
                for row in 0..h {
                    for col in 0..w {
                        let src = (row * w + col) as usize;
                        let alpha = buf.get(src).copied().unwrap_or(0);
                        let dst = (((oy + row) * ATLAS_SIZE + (ox + col)) * 4) as usize;
                        self.atlas[dst] = 255;
                        self.atlas[dst + 1] = 255;
                        self.atlas[dst + 2] = 255;
                        self.atlas[dst + 3] = alpha;
                    }
                }
            }
            BitmapBuffer::Rgba(buf) => {
                // 彩色字形（emoji）：直接拷，但强制白色以配合前景色染色
                for row in 0..h {
                    for col in 0..w {
                        let src = ((row * w + col) * 4) as usize;
                        let alpha = buf.get(src + 3).copied().unwrap_or(0);
                        let dst = (((oy + row) * ATLAS_SIZE + (ox + col)) * 4) as usize;
                        self.atlas[dst] = 255;
                        self.atlas[dst + 1] = 255;
                        self.atlas[dst + 2] = 255;
                        self.atlas[dst + 3] = alpha;
                    }
                }
            }
        }

        self.cursor_x += w;
        self.shelf_height = self.shelf_height.max(h);
        self.dirty = true;

        Ok(GlyphSlot {
            x: ox,
            y: oy,
            width: w,
            height: h,
            left: glyph.left,
            top: glyph.top,
        })
    }

    /// 粗体字面按需加载，缓存起来。
    fn bold_font_key(&mut self) -> Result<FontKey> {
        if let Some(k) = self.bold_key {
            return Ok(k);
        }
        let desc = FontDesc::new(
            self.family.clone(),
            Style::Description {
                slant: Slant::Normal,
                weight: Weight::Bold,
            },
        );
        let k = self.rasterizer.load_font(&desc, self.font_size)?;
        self.bold_key = Some(k);
        Ok(k)
    }
}
